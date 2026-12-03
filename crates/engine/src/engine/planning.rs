//! The actor's part in planning: asking the ref questions a plan template
//! leaves open, off the actor's task, and holding an undo back until the
//! repositories its batch touched have been probed again.

use super::{Actor, Internal};
use crate::plan::{plan, queries_for, Plan, PlanTemplate, RefAnswers};
use crate::Selection;
use git_scylla_core::{Action, BatchId, Job, RepoId, RepoSnapshot};
use git_scylla_probe::{RefQuery, RefRequest};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::oneshot;

/// An undo plan waiting for the repositories its batch touched to be probed
/// again.
///
/// Undo is only safe while a repository is where the job left it, and the
/// snapshot the engine already holds can be from before anything moved it —
/// nothing tells the engine about a commit made outside it unless a watcher
/// happens to be running. So the plan is built only from probes started after
/// it was asked for.
pub(super) struct UndoWait {
    jobs: Vec<Job>,
    /// Probes numbered below this were started before the undo was asked for,
    /// and may have read the repository before whatever happened to it since.
    after: u64,
    /// Repositories still owed a probe started after the request.
    pending: HashSet<RepoId>,
    /// Repositories that have had one, and whose snapshot may be planned from.
    fresh: HashSet<RepoId>,
    reply: oneshot::Sender<Plan>,
}

impl Actor {
    /// Plan `action` over `sel`, replying once its ref questions are answered.
    pub(super) fn plan_action(
        &mut self,
        action: Action,
        sel: Selection,
        reply: oneshot::Sender<Plan>,
    ) {
        let now = SystemTime::now();
        self.observe_route(now);
        let snaps = self.sorted_snapshots();
        let t = plan(&action, &snaps, &sel, now, &self.config.policy, self.network.routable());
        self.spawn_resolve(t, snaps, reply);
    }

    pub(super) fn ref_requests(
        &self,
        t: &PlanTemplate,
    ) -> Vec<(RefQuery, Vec<RepoId>, Vec<RefRequest>)> {
        let mut work = Vec::new();
        for (query, ids) in queries_for(t) {
            let mut asked = Vec::with_capacity(ids.len());
            let mut reqs = Vec::with_capacity(ids.len());
            for id in ids {
                let Some(found) = self.found.get(&id) else { continue };
                let remotes = self
                    .snapshots
                    .get(&id)
                    .map(|s| s.remotes.iter().map(|r| r.name.clone()).collect())
                    .unwrap_or_default();
                reqs.push(RefRequest { per_worktree_dir: found.per_worktree_dir.clone(), remotes });
                asked.push(id);
            }
            if !reqs.is_empty() {
                work.push((query, asked, reqs));
            }
        }
        work
    }

    pub(super) fn spawn_resolve(
        &self,
        t: PlanTemplate,
        snaps: Vec<RepoSnapshot>,
        reply: oneshot::Sender<Plan>,
    ) {
        let work = self.ref_requests(&t);
        let probe = Arc::clone(&self.probe);
        tokio::spawn(async move {
            let mut answers = RefAnswers::new();
            for (query, ids, reqs) in work {
                answers.extend(ids.into_iter().zip(probe.refs(reqs, query).await));
            }
            let _ = reply.send(crate::plan::resolve(t, &snaps, &answers));
        });
    }

    /// Ask for a re-probe of every repository `batch` touched, and plan the
    /// undo once each has answered or [`Self::undo_bound`] has passed.
    ///
    /// The reply waits; the actor does not. The answers arrive as ordinary
    /// probes, so everything else carries on being served in the meantime.
    pub(super) fn plan_undo(&mut self, batch: BatchId, reply: oneshot::Sender<Plan>) {
        let Some(run) = self.batches.get(&batch).filter(|run| run.batch.undoes.is_none()) else {
            let t = crate::plan::no_undo(SystemTime::now(), &self.config.policy);
            self.spawn_resolve(t, Vec::new(), reply);
            return;
        };
        let jobs: Vec<Job> =
            run.batch.jobs.iter().filter_map(|id| self.jobs.get(id).cloned()).collect();
        // One the engine no longer holds is never probed, so it is not waited
        // for either: it is planned without a snapshot, which skips it.
        let pending: HashSet<RepoId> =
            jobs.iter().map(|j| j.repo.clone()).filter(|r| self.found.contains_key(r)).collect();
        for repo in &pending {
            self.request_probe(repo);
        }
        let id = self.next_undo;
        self.next_undo += 1;
        let empty = pending.is_empty();
        let after = self.next_probe;
        self.undos.insert(id, UndoWait { jobs, after, pending, fresh: HashSet::new(), reply });
        if empty {
            self.finish_undo(id);
            return;
        }
        let (internal, bound) = (self.internal.clone(), self.undo_bound());
        tokio::spawn(async move {
            tokio::time::sleep(bound).await;
            let _ = internal.send(Internal::UndoExpired(id)).await;
        });
    }

    /// How long an undo waits for its re-probes before planning without the
    /// ones still missing: a safety net, not the probe timeout.
    ///
    /// Each probe's own timeout starts only once it holds one of the probe
    /// slots, so the time a re-probe takes to come back is its place in the
    /// queue plus its own timeout. Every probe owed or in flight when the
    /// undo is asked for can be ahead of this undo's, and none holds a slot
    /// for longer than a probe timeout, so they drain in that many waves of
    /// one timeout each; one wave more covers a re-probe that had to wait for
    /// its repository's previous probe to finish. A repository whose re-probe
    /// cannot even start because a job holds it is given no more than this:
    /// the plan does not wait out a job.
    pub(super) fn undo_bound(&self) -> Duration {
        let slots = self.config.limits.local.max(1);
        let waves = self.traffic.owed().div_ceil(slots) + 1;
        self.config.probe_timeout.saturating_mul(u32::try_from(waves).unwrap_or(u32::MAX))
    }

    /// Plan undo `id` from the snapshots probed since it was asked for. A
    /// repository still waiting has no such snapshot, and is skipped as stale.
    pub(super) fn finish_undo(&mut self, id: u64) {
        let Some(wait) = self.undos.remove(&id) else { return };
        let mut snaps: Vec<RepoSnapshot> =
            wait.fresh.iter().filter_map(|r| self.snapshots.get(r).cloned()).collect();
        snaps.sort_by(|a, b| a.path.cmp(&b.path));
        let t = crate::plan::undo(&wait.jobs, &snaps, SystemTime::now(), &self.config.policy);
        // Resolving checks each branch against the family's other members,
        // which the undo itself does not touch.
        let families: HashSet<RepoId> = snaps.iter().map(|s| s.family().clone()).collect();
        let siblings: Vec<RepoSnapshot> = self
            .snapshots
            .values()
            .filter(|s| families.contains(s.family()) && !wait.fresh.contains(&s.id))
            .cloned()
            .collect();
        snaps.extend(siblings);
        self.spawn_resolve(t, snaps, wait.reply);
    }

    /// Count a probe's answer towards every undo waiting on its repository,
    /// if it started late enough to have seen what the undo needs to know.
    pub(super) fn undo_probed(&mut self, repo: &RepoId, started: u64) {
        // An answer for a repository the engine no longer holds was not
        // stored, so it has nothing to plan from.
        let stored = self.found.contains_key(repo);
        let mut ready = Vec::new();
        for (id, wait) in &mut self.undos {
            if started < wait.after || !wait.pending.remove(repo) {
                continue;
            }
            if stored {
                wait.fresh.insert(repo.clone());
            }
            if wait.pending.is_empty() {
                ready.push(*id);
            }
        }
        for id in ready {
            self.finish_undo(id);
        }
    }
}
