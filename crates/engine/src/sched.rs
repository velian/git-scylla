//! Deciding what may run right now.
//!
//! Three constraints, satisfied together without deadlocking each other:
//!
//! * **One job per family, ever.** Two concurrent `git` processes in one
//!   repository contend for `index.lock`, and a repository and its linked
//!   worktrees share one git directory: two fetches into it at once race on
//!   its refs. A repository with no worktrees is a family of one.
//! * **Global concurrency**, separately for network and local work.
//! * **Per-host concurrency** for network work, so many fetches against one
//!   host do not invite rate limiting or SSH `MaxSessions` refusals.
//!
//! Permits are acquired by the scheduler, before spawning, and moved into the
//! task so they release on drop — acquiring inside the task would let the
//! priority class and per-host cap become mere suggestions.
//!
//! A job's deadline is not decided by the scheduler, but it is a limit too, so
//! it lives here: [`Limits::deadline_for`] chooses it from the action, and the
//! actor asks for it when it spawns the job.

use git_scylla_core::{Action, JobId, JobOrigin, RepoId};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Concurrency and deadline limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Concurrent network jobs across all hosts. Eight: the constraint is the
    /// far end, which rate-limits or refuses SSH `MaxSessions` past that.
    pub network: usize,
    /// Concurrent local jobs. `num_cpus`, because local work is CPU- and
    /// disk-bound rather than latency-bound.
    pub local: usize,
    /// Concurrent network jobs against any single host.
    pub per_host: usize,
    /// Deadline per step for anything that talks to a remote.
    pub network_timeout: Duration,
    /// Deadline per step for local work in git's own code: a checkout, a
    /// reset, a stash, a branch, a local tag, a custom command not marked as
    /// network. Generous, because a checkout killed part-way leaves a
    /// half-updated worktree, and in a large repository rewriting one takes
    /// more than a few seconds.
    pub local_timeout: Duration,
    /// Deadline per step for a commit. Its hooks are the user's own code,
    /// often their test suite, and how long that takes is theirs to decide;
    /// this is only the point at which a hung hook stops holding the
    /// repository.
    pub commit_timeout: Duration,
}

impl Limits {
    /// The deadline for each step of a job running `action`.
    ///
    /// Matched exhaustively rather than through `Action::is_network`, so a new
    /// action does not compile until someone has decided how long it gets
    /// (see `docs/adr/0001-exhaustive-matches-on-action.md`).
    pub fn deadline_for(&self, action: &Action) -> Duration {
        match action {
            Action::Fetch { .. }
            | Action::Pull { .. }
            | Action::Push { .. }
            | Action::SyncDefault { .. }
            | Action::DevTag { push: Some(_), .. }
            | Action::Custom { network: true, .. } => self.network_timeout,
            // `--no-verify` skips `pre-commit` and `commit-msg` but not
            // `post-commit`, so a commit always runs some of the user's code.
            Action::Commit { .. } => self.commit_timeout,
            Action::Checkout { .. }
            | Action::CheckoutDefault { .. }
            | Action::Stash { .. }
            | Action::StashPop
            | Action::Branch { .. }
            | Action::Reset { .. }
            | Action::DevTag { push: None, .. }
            | Action::Custom { network: false, .. } => self.local_timeout,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            network: 8,
            local: std::thread::available_parallelism().map_or(4, |n| n.get()),
            per_host: 3,
            network_timeout: Duration::from_secs(60),
            local_timeout: Duration::from_secs(60),
            commit_timeout: Duration::from_secs(10 * 60),
        }
    }
}

/// A job waiting to run, reduced to what scheduling needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub job: JobId,
    pub repo: RepoId,
    /// The lock this job holds while it runs: the repository's family (see
    /// `RepoKind::family`), so no two jobs share a git directory at once.
    pub family: RepoId,
    /// Bucket key for the per-host cap. `None` shares one bucket: a path
    /// remote and an unparseable URL contend with each other and nothing else.
    pub host: Option<String>,
    pub class: JobOrigin,
    pub network: bool,
}

/// A job cleared to start, with the permits that authorise it. Dropping this
/// without spawning releases the permits.
#[derive(Debug)]
pub struct Launch {
    pub job: JobId,
    /// Carried so a caller that decides not to start the job can still hand
    /// it back via [`Scheduler::finished`].
    pub repo: RepoId,
    pub permits: Permits,
}

/// Capacity held for the lifetime of one job.
#[derive(Debug)]
pub struct Permits {
    _global: OwnedSemaphorePermit,
    /// `None` for local work, which has no host.
    _host: Option<OwnedSemaphorePermit>,
}

pub struct Scheduler {
    limits: Limits,
    network: Arc<Semaphore>,
    local: Arc<Semaphore>,
    /// Created lazily as hosts are seen.
    hosts: HashMap<Option<String>, Arc<Semaphore>>,
    /// Ready to run, in arrival order, one queue per priority class.
    ready: [VecDeque<Ticket>; 2],
    /// Waiting only because their family is busy, keyed by family.
    per_repo: HashMap<RepoId, VecDeque<Ticket>>,
    /// Families with a job in flight.
    busy: HashSet<RepoId>,
    /// Repositories with a job in flight, and the family each one holds.
    running: HashMap<RepoId, RepoId>,
}

fn class_index(class: JobOrigin) -> usize {
    match class {
        JobOrigin::User => 0,
        JobOrigin::Background => 1,
    }
}

impl Scheduler {
    pub fn new(limits: Limits) -> Self {
        Self {
            network: Arc::new(Semaphore::new(limits.network)),
            local: Arc::new(Semaphore::new(limits.local)),
            hosts: HashMap::new(),
            ready: [VecDeque::new(), VecDeque::new()],
            per_repo: HashMap::new(),
            busy: HashSet::new(),
            running: HashMap::new(),
            limits,
        }
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Accept a job. If its family already has something in flight, the job
    /// goes to that family's own queue instead of `ready` — making
    /// per-family serialization a property of the data structure, not a
    /// check someone could forget.
    pub fn enqueue(&mut self, ticket: Ticket) {
        if self.busy.contains(&ticket.family) {
            self.per_repo.entry(ticket.family.clone()).or_default().push_back(ticket);
        } else {
            self.ready[class_index(ticket.class)].push_back(ticket);
        }
    }

    /// Everything that can start now, in priority order: `User` before
    /// `Background`, FIFO within a class, except that a job whose host is
    /// saturated does not block the jobs behind it in the queue.
    pub fn launchable(&mut self) -> Vec<Launch> {
        let mut launched = Vec::new();
        for class in 0..self.ready.len() {
            let mut deferred = VecDeque::new();
            while let Some(ticket) = self.ready[class].pop_front() {
                // May have gone busy since it was queued.
                if self.busy.contains(&ticket.family) {
                    self.per_repo.entry(ticket.family.clone()).or_default().push_back(ticket);
                    continue;
                }
                match self.acquire(&ticket) {
                    Some(permits) => {
                        self.busy.insert(ticket.family.clone());
                        self.running.insert(ticket.repo.clone(), ticket.family.clone());
                        launched.push(Launch {
                            job: ticket.job,
                            repo: ticket.repo.clone(),
                            permits,
                        });
                    }
                    None => deferred.push_back(ticket),
                }
            }
            self.ready[class] = deferred;
        }
        launched
    }

    /// Global permit first, host permit second, always — the fixed order
    /// rules out deadlock between the two.
    fn acquire(&mut self, ticket: &Ticket) -> Option<Permits> {
        if !ticket.network {
            let global = Arc::clone(&self.local).try_acquire_owned().ok()?;
            return Some(Permits { _global: global, _host: None });
        }
        let global = Arc::clone(&self.network).try_acquire_owned().ok()?;
        let host_sem = Arc::clone(
            self.hosts
                .entry(ticket.host.clone())
                .or_insert_with(|| Arc::new(Semaphore::new(self.limits.per_host))),
        );
        match host_sem.try_acquire_owned() {
            Ok(host) => Some(Permits { _global: global, _host: Some(host) }),
            // `global` drops here, releasing it.
            Err(_) => None,
        }
    }

    /// A job finished. Releases its family and promotes the next job queued
    /// against it, if any. The caller must drop the job's [`Permits`] first,
    /// or freed capacity won't be visible until the next pump.
    pub fn finished(&mut self, repo: &RepoId) {
        let Some(family) = self.running.remove(repo) else { return };
        self.busy.remove(&family);
        if let Some(queue) = self.per_repo.get_mut(&family) {
            if let Some(next) = queue.pop_front() {
                self.ready[class_index(next.class)].push_back(next);
            }
            if queue.is_empty() {
                self.per_repo.remove(&family);
            }
        }
    }

    /// Remove every queued job matching `pred`, returning them, for batch
    /// cancellation. Running jobs are killed separately, through their
    /// process group, by `crates/exec`.
    pub fn drain_queued(&mut self, pred: impl Fn(&Ticket) -> bool) -> Vec<Ticket> {
        let mut removed = Vec::new();
        for queue in &mut self.ready {
            let mut kept = VecDeque::new();
            while let Some(t) = queue.pop_front() {
                if pred(&t) {
                    removed.push(t);
                } else {
                    kept.push_back(t);
                }
            }
            *queue = kept;
        }
        self.per_repo.retain(|_, queue| {
            let mut kept = VecDeque::new();
            while let Some(t) = queue.pop_front() {
                if pred(&t) {
                    removed.push(t);
                } else {
                    kept.push_back(t);
                }
            }
            *queue = kept;
            !queue.is_empty()
        });
        removed
    }

    /// Has this repository itself a job in flight?
    pub fn is_busy(&self, repo: &RepoId) -> bool {
        self.running.contains_key(repo)
    }

    /// Has any member of this family a job in flight?
    pub fn is_family_busy(&self, family: &RepoId) -> bool {
        self.busy.contains(family)
    }

    pub fn queued(&self) -> usize {
        self.ready.iter().map(|q| q.len()).sum::<usize>()
            + self.per_repo.values().map(|q| q.len()).sum::<usize>()
    }

    pub fn in_flight(&self) -> usize {
        self.running.len()
    }

    pub fn is_idle(&self) -> bool {
        self.queued() == 0 && self.in_flight() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(n: usize) -> RepoId {
        RepoId::from_canonical(format!("/r/{n}"))
    }

    fn net(job: u64, r: usize, host: Option<&str>) -> Ticket {
        Ticket {
            job: JobId(job),
            repo: repo(r),
            family: repo(r),
            host: host.map(str::to_string),
            class: JobOrigin::User,
            network: true,
        }
    }

    fn local(job: u64, r: usize) -> Ticket {
        Ticket {
            job: JobId(job),
            repo: repo(r),
            family: repo(r),
            host: None,
            class: JobOrigin::User,
            network: false,
        }
    }

    fn limits(network: usize, per_host: usize) -> Limits {
        Limits { network, per_host, local: 4, ..Default::default() }
    }

    #[test]
    fn the_global_network_cap_is_respected() {
        let mut s = Scheduler::new(limits(4, 99));
        for i in 0..50 {
            s.enqueue(net(i as u64, i, Some("github.com")));
        }
        let first = s.launchable();
        assert_eq!(first.len(), 4, "the global cap is 4");
        assert_eq!(s.queued(), 46);
        // Nothing more starts until something finishes and its permits drop.
        assert!(s.launchable().is_empty());
    }

    #[test]
    fn capacity_frees_only_when_the_permits_drop() {
        let mut s = Scheduler::new(limits(2, 99));
        s.enqueue(net(1, 1, Some("h")));
        s.enqueue(net(2, 2, Some("h")));
        s.enqueue(net(3, 3, Some("h")));
        let launched = s.launchable();
        assert_eq!(launched.len(), 2);

        // Marking the repository free is not enough; the permit is the capacity.
        s.finished(&repo(1));
        assert!(s.launchable().is_empty(), "the permit is still held");

        drop(launched);
        assert_eq!(s.launchable().len(), 1);
    }

    #[test]
    fn the_per_host_cap_holds_and_does_not_serialize_across_hosts() {
        // Both halves matter: a per-host cap that accidentally serializes
        // everything is not obviously broken.
        let mut s = Scheduler::new(limits(8, 2));
        for i in 0..30 {
            let host = ["a.example", "b.example", "c.example"][i % 3];
            s.enqueue(net(i as u64, i, Some(host)));
        }
        let launched = s.launchable();
        // 3 hosts x 2 = 6, under the global cap of 8: per-host is the binding constraint.
        assert_eq!(launched.len(), 6, "expected 2 per host across 3 hosts");
        assert!(launched.len() < 8, "and the global cap should not be the binding constraint");
    }

    #[test]
    fn a_saturated_host_does_not_block_jobs_behind_it() {
        // Strict FIFO would let one rate-limited host stall a whole batch.
        let mut s = Scheduler::new(limits(8, 1));
        s.enqueue(net(1, 1, Some("slow")));
        s.enqueue(net(2, 2, Some("slow")));
        s.enqueue(net(3, 3, Some("slow")));
        s.enqueue(net(4, 4, Some("fast")));

        let launched = s.launchable();
        let ids: Vec<u64> = launched.iter().map(|l| l.job.0).collect();
        assert_eq!(ids, vec![1, 4], "job 4 started despite 2 and 3 being blocked");
        assert_eq!(s.queued(), 2);
    }

    #[test]
    fn hosts_with_no_name_share_one_bucket() {
        // A path remote and an unparseable URL contend with each other and with
        // nothing else, which is right for both.
        let mut s = Scheduler::new(limits(8, 2));
        for i in 0..5 {
            s.enqueue(net(i as u64, i, None));
        }
        assert_eq!(s.launchable().len(), 2);
    }

    #[test]
    fn local_and_network_capacity_are_independent() {
        let mut s =
            Scheduler::new(Limits { network: 1, local: 2, per_host: 1, ..Default::default() });
        s.enqueue(net(1, 1, Some("h")));
        s.enqueue(net(2, 2, Some("h")));
        s.enqueue(local(3, 3));
        s.enqueue(local(4, 4));
        s.enqueue(local(5, 5));
        let launched = s.launchable();
        let ids: Vec<u64> = launched.iter().map(|l| l.job.0).collect();
        assert_eq!(ids, vec![1, 3, 4], "1 network + 2 local, and job 2 waits on the network cap");
    }

    #[test]
    fn two_jobs_for_one_repository_never_run_together() {
        // The rule that keeps index.lock contention from presenting as random
        // failure.
        let mut s = Scheduler::new(limits(8, 8));
        s.enqueue(net(1, 1, Some("h")));
        s.enqueue(net(2, 1, Some("h")));
        s.enqueue(net(3, 1, Some("h")));

        let first = s.launchable();
        assert_eq!(first.len(), 1);
        assert!(s.is_busy(&repo(1)));
        assert_eq!(s.queued(), 2, "the other two wait on the repository, not on capacity");

        drop(first);
        assert!(s.launchable().is_empty(), "still busy until finished() is called");

        s.finished(&repo(1));
        let second = s.launchable();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].job, JobId(2), "FIFO within the repository");
        drop(second);
        s.finished(&repo(1));
        assert_eq!(s.launchable()[0].job, JobId(3));
    }

    #[test]
    fn two_members_of_one_family_never_run_together() {
        // A worktree shares its main repository's git directory, so two
        // fetches into it at once would race on its refs.
        let mut s = Scheduler::new(limits(8, 8));
        let in_family = |job, r| Ticket { family: repo(1), ..net(job, r, Some("h")) };
        s.enqueue(in_family(1, 1));
        s.enqueue(in_family(2, 2));
        s.enqueue(net(3, 3, Some("h")));

        let first: Vec<u64> = s.launchable().iter().map(|l| l.job.0).collect();
        assert_eq!(first, vec![1, 3], "another family is not held up");
        assert!(s.is_busy(&repo(1)));
        assert!(!s.is_busy(&repo(2)), "the worktree itself is not running anything");
        assert!(s.is_family_busy(&repo(1)));

        s.finished(&repo(1));
        let second: Vec<u64> = s.launchable().iter().map(|l| l.job.0).collect();
        assert_eq!(second, vec![2]);
        s.finished(&repo(2));
        assert!(!s.is_family_busy(&repo(1)));
    }

    #[test]
    fn a_repository_that_goes_busy_after_queueing_is_re_queued_not_run() {
        let mut s = Scheduler::new(limits(8, 8));
        s.enqueue(net(1, 1, Some("h")));
        let held = s.launchable();
        // Job 2 arrives for the same repository while job 1 runs.
        s.enqueue(net(2, 1, Some("h")));
        assert!(s.launchable().is_empty());
        drop(held);
        s.finished(&repo(1));
        assert_eq!(s.launchable().len(), 1);
    }

    #[test]
    fn user_jobs_outrank_background_ones() {
        let mut s = Scheduler::new(limits(2, 8));
        let bg =
            |job: u64, r: usize| Ticket { class: JobOrigin::Background, ..net(job, r, Some("h")) };
        // Background arrives first, so only priority can reorder them.
        s.enqueue(bg(1, 1));
        s.enqueue(bg(2, 2));
        s.enqueue(net(3, 3, Some("h")));
        s.enqueue(net(4, 4, Some("h")));

        let ids: Vec<u64> = s.launchable().iter().map(|l| l.job.0).collect();
        assert_eq!(ids, vec![3, 4], "the user's jobs go first even though they queued last");
    }

    #[test]
    fn background_work_that_never_runs_is_correct_behaviour() {
        // No ageing, no starvation guarantee: if the user keeps the engine
        // busy, automatic fetching simply waits.
        let mut s = Scheduler::new(limits(1, 8));
        s.enqueue(Ticket { class: JobOrigin::Background, ..net(1, 1, Some("h")) });
        for round in 0..5 {
            s.enqueue(net(10 + round, 10 + round as usize, Some("h")));
            let launched = s.launchable();
            assert_eq!(launched.len(), 1);
            assert_ne!(launched[0].job, JobId(1), "the background job must keep waiting");
            let r = repo(10 + round as usize);
            drop(launched);
            s.finished(&r);
        }
        // ...and it does run once the user stops.
        assert_eq!(s.launchable()[0].job, JobId(1));
    }

    #[test]
    fn each_action_gets_a_deadline_that_fits_it() {
        use git_scylla_core::{version::Bump, Oid, PullMode, ResetMode, SyncPlan};
        let limits = Limits::default();
        let secs = |action: Action| limits.deadline_for(&action).as_secs();

        // A commit runs the user's hooks.
        assert_eq!(
            secs(Action::Commit { message: "m".into(), stage_all: true, no_verify: false }),
            600
        );
        assert_eq!(
            secs(Action::Commit { message: "m".into(), stage_all: true, no_verify: true }),
            600
        );

        // Local work in git's own code.
        let tag = |push: Option<&str>| Action::DevTag {
            channel: "dev".into(),
            bump: Bump::Minor,
            name: Some("v0.1.0-dev.1".into()),
            push: push.map(str::to_string),
        };
        let custom =
            |network: bool| Action::Custom { args: vec!["gc".into()], network, mutating: true };
        for local in [
            Action::Checkout { rev: "main".into(), create: false },
            Action::CheckoutDefault { branch: Some("main".into()), only_if_upstream_gone: false },
            Action::Reset { to: Oid::parse(&"a".repeat(40)).unwrap(), mode: ResetMode::Hard },
            Action::Stash { include_untracked: true },
            Action::StashPop,
            Action::Branch { name: "b".into(), from: None },
            tag(None),
            custom(false),
        ] {
            assert_eq!(limits.deadline_for(&local).as_secs(), 60, "{local:?}");
        }

        // Network work keeps the deadline it always had.
        let sync = SyncPlan { default: "main".into(), back_to: "b".into(), stash: false };
        for network in [
            Action::Fetch { prune: true, tags: false },
            Action::Pull { mode: PullMode::FfOnly },
            Action::Push { set_upstream: None, force_with_lease: false },
            Action::SyncDefault { mode: PullMode::FfOnly, plan: Some(sync) },
            tag(Some("origin")),
            custom(true),
        ] {
            assert_eq!(limits.deadline_for(&network).as_secs(), 60, "{network:?}");
        }
    }

    #[test]
    fn the_deadlines_come_from_the_limits_they_were_given() {
        // The seam tests use to see a deadline fire without waiting a minute.
        let limits = Limits {
            network_timeout: Duration::from_millis(1),
            local_timeout: Duration::from_millis(2),
            commit_timeout: Duration::from_millis(3),
            ..Default::default()
        };
        let ms = |action: Action| limits.deadline_for(&action).as_millis();
        assert_eq!(ms(Action::Fetch { prune: false, tags: false }), 1);
        assert_eq!(ms(Action::StashPop), 2);
        assert_eq!(
            ms(Action::Commit { message: "m".into(), stage_all: false, no_verify: false }),
            3
        );
    }

    #[test]
    fn cancellation_drains_queued_jobs_from_both_kinds_of_queue() {
        let mut s = Scheduler::new(limits(1, 8));
        s.enqueue(net(1, 1, Some("h")));
        let running = s.launchable();
        assert_eq!(running.len(), 1);

        s.enqueue(net(2, 2, Some("h"))); // waiting on capacity
        s.enqueue(net(3, 1, Some("h"))); // waiting on repository 1
        assert_eq!(s.queued(), 2);

        let cancelled = s.drain_queued(|_| true);
        let mut ids: Vec<u64> = cancelled.iter().map(|t| t.job.0).collect();
        ids.sort();
        assert_eq!(ids, vec![2, 3], "both queues are drained; the running job is not");
        assert_eq!(s.queued(), 0);
        assert_eq!(s.in_flight(), 1);
        drop(running);
    }

    #[test]
    fn cancellation_can_be_selective() {
        let mut s = Scheduler::new(limits(0, 8));
        s.enqueue(net(1, 1, Some("h")));
        s.enqueue(Ticket { class: JobOrigin::Background, ..net(2, 2, Some("h")) });
        let removed = s.drain_queued(|t| t.class == JobOrigin::Background);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].job, JobId(2));
        assert_eq!(s.queued(), 1);
    }

    #[test]
    fn a_launch_names_its_repository_so_it_can_be_handed_back() {
        // Without this a caller that declines to run the job can never release it.
        let mut s = Scheduler::new(limits(4, 4));
        s.enqueue(net(1, 7, Some("h")));
        let launched = s.launchable();
        assert_eq!(launched[0].repo, repo(7));

        // Hand it back without running it.
        let handed_back = launched[0].repo.clone();
        drop(launched);
        s.finished(&handed_back);
        assert!(s.is_idle());
    }

    #[test]
    fn idle_means_nothing_queued_and_nothing_running() {
        let mut s = Scheduler::new(limits(4, 4));
        assert!(s.is_idle());
        s.enqueue(net(1, 1, Some("h")));
        assert!(!s.is_idle());
        let l = s.launchable();
        assert!(!s.is_idle());
        drop(l);
        s.finished(&repo(1));
        assert!(s.is_idle());
    }
}
