//! The actor's automatic fetching: which repositories are due, what a
//! finished fetch says about its family and about the network, and a fetch
//! interval that changes under a running engine.

use super::Actor;
use crate::handle::Event;
use crate::policy::{
    after_attempt, due, manual_attempt, offline_attempt, Attempt, Reachability, Reached,
    BACKGROUND_FETCH,
};
use git_scylla_core::{
    looks_offline, Action, FetchHealth, FetchSchedule, Job, JobOrigin, JobState, ProbeOutcome,
    RepoId, RepoSnapshot, Stream,
};
use std::time::{Duration, SystemTime};

impl Actor {
    pub(super) fn fetch_due(&mut self) {
        let now = SystemTime::now();
        // Before anything that might skip the tick: the verdict is also what
        // the user is shown, and it must not go stale because fetching is off.
        self.observe_route(now);

        if !self.scans.first_settled() || !self.config.fetch.enabled {
            return;
        }
        if self.user_batch_in_flight() {
            return;
        }

        let snaps = self.sorted_snapshots();
        let due: Vec<&RepoSnapshot> = due(now, &snaps, &self.config.fetch, &self.config.policy)
            .into_iter()
            .filter(|repo| {
                let family = self.family_of(repo);
                !self.sched.is_family_busy(family)
                    && !self.queued_for_family(family)
                    && self.found.contains_key(repo)
            })
            .filter_map(|repo| self.snapshots.get(&repo))
            .collect();
        let admitted = self.network.admit(now, &due, &self.config.fetch);
        for repo in admitted {
            self.start_background_fetch(repo);
        }
    }

    /// Take a new fetch interval, pulling in every schedule now due later
    /// than the new interval allows.
    pub(super) fn set_fetch_interval(&mut self, interval: Duration) {
        self.config.fetch.interval = interval;
        let now = SystemTime::now();
        let fetch = self.config.fetch.clone();
        let moved: Vec<RepoSnapshot> = self
            .snapshots
            .values_mut()
            .filter_map(|s| match s.fetch.schedule {
                FetchSchedule::Due(at) => {
                    let bound = fetch.next_due(s.kind.family(&s.id), now);
                    (at > bound).then(|| {
                        s.fetch.schedule = FetchSchedule::Due(bound);
                        s.clone()
                    })
                }
                _ => None,
            })
            .collect();
        if !moved.is_empty() {
            self.emit(Event::ReposUpserted(moved));
        }
    }

    /// Ask the routing table, which costs nothing and answers for the whole
    /// machine. Asked before anything is spawned: with no route nothing runs,
    /// so nothing fails, so there is no failure to attribute to a repository.
    pub(super) fn observe_route(&mut self, now: SystemTime) {
        let exists = self.config.routes.exists();
        self.observe_network(|n| n.saw_route(now, exists));
    }

    /// Change the network verdict, and say so if what the user is told about
    /// it changed. The one place `NetworkChanged` is emitted.
    pub(super) fn observe_network(&mut self, see: impl FnOnce(&mut Reachability)) {
        let before = self.network.verdict().outage();
        see(&mut self.network);
        let after = self.network.verdict();
        if after.outage() != before {
            self.emit(Event::NetworkChanged(after));
        }
    }

    pub(super) fn user_batch_in_flight(&self) -> bool {
        self.batches.values().any(|b| b.batch.origin == JobOrigin::User && b.outstanding > 0)
    }

    /// Has any member of `family` a job that has not finished?
    pub(super) fn queued_for_family(&self, family: &RepoId) -> bool {
        self.jobs.values().any(|j| !j.state.is_terminal() && self.family_of(&j.repo) == family)
    }

    pub(super) fn start_background_fetch(&mut self, repo: RepoId) {
        let id = self.alloc_job();
        let job = Job::queued(id, None, JobOrigin::Background, repo, BACKGROUND_FETCH);
        self.enqueue(job, true);
    }

    pub(super) fn record_fetch(&mut self, job: &Job) {
        if !matches!(job.action, Action::Fetch { .. }) {
            return;
        }
        let outcome = match &job.state {
            JobState::Ok => Attempt::Ok,
            JobState::Failed { .. } => Attempt::Failed(first_error(job)),
            _ => return,
        };
        let Some(hosted) = self.snapshots.get(&job.repo).map(RepoSnapshot::has_remote_host) else {
            return;
        };
        let now = SystemTime::now();

        // Only a remote host is evidence about the network. A path remote
        // works with the wifi off, and letting it vote would lift a verdict it
        // knows nothing about.
        if hosted {
            let reached = match outcome {
                Attempt::Failed(_) if looks_offline(&job.log) => Reached::No,
                _ => Reached::Yes,
            };
            let fetch = self.config.fetch.clone();
            self.observe_network(|n| n.saw_fetch(now, reached, &fetch));
        }

        let Some(snap) = self.snapshots.get(&job.repo) else { return };
        // The schedule is the family's: one fetch moved every member's remote
        // refs. Keyed by the family, so it does not depend on which member ran.
        let family = snap.family().clone();
        // A failure recorded while the machine cannot get out says nothing
        // about this repository, so it is not allowed to spend its budget.
        let health = match (hosted && self.network.is_down(), job.origin) {
            (true, _) => offline_attempt(&snap.fetch, now),
            (false, JobOrigin::User) => {
                manual_attempt(&snap.fetch, &family, now, outcome, &self.config.fetch)
            }
            (false, JobOrigin::Background) => {
                after_attempt(&snap.fetch, &family, now, outcome, &self.config.fetch)
            }
        };
        let shared: Vec<RepoSnapshot> = self
            .snapshots
            .values_mut()
            .filter(|s| s.family() == &family)
            .filter(|s| s.id == job.repo || s.fetch.schedule != FetchSchedule::Disabled)
            .map(|s| {
                s.fetch = health.clone();
                s.clone()
            })
            .collect();
        self.cache.changed();
        // The member that ran is re-probed and announced anyway; the others
        // would otherwise show the old fetch until their next probe.
        let others: Vec<RepoSnapshot> = shared.into_iter().filter(|s| s.id != job.repo).collect();
        if !others.is_empty() {
            self.emit(Event::ReposUpserted(others));
        }
    }
}

/// The fetch health a newly probed repository should carry.
///
/// Fetch health is the engine's, built up over fetches; a probe only says
/// where it starts and when it has to stop. A probe that did not succeed says
/// neither — a failed snapshot reads as having no remotes because nothing was
/// read, not because there are none — so it keeps whatever was there. Taking
/// it at its word would drop a quarantine the user is meant to lift by hand.
pub(super) fn carried_health(
    previous: Option<&RepoSnapshot>,
    probed: FetchHealth,
    outcome: &ProbeOutcome,
) -> FetchHealth {
    if *outcome != ProbeOutcome::Ok {
        return previous.map_or(probed, |prev| prev.fetch.clone());
    }
    if probed.schedule == FetchSchedule::Disabled {
        return probed;
    }
    match previous {
        Some(prev) if prev.fetch.schedule != FetchSchedule::Disabled => prev.fetch.clone(),
        _ => probed,
    }
}

fn first_error(job: &Job) -> &str {
    job.log
        .iter()
        .find(|l| l.stream == Stream::Stderr && !l.text.trim().is_empty())
        .map(|l| l.text.as_str())
        .unwrap_or("the fetch failed with no output")
}
