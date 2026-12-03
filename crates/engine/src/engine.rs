//! The actor: a single `tokio::task` owning every mutable map — snapshots,
//! jobs, batches, scans, the scheduler, probe bookkeeping.
//!
//! This file holds its state, its loop, and the two dispatches, `on_cmd` and
//! `on_internal`, which read as a list of what happens. What each thing does
//! is in a submodule, by subject:
//!
//! - `repos`: discovery walks, probes, invalidations and the startup cache's
//!   file — how rows arrive, are kept current, and go
//! - `jobs`: batches and jobs, from queueing through launch to settling
//! - `fetch`: automatic fetching, fetch health and the network verdict
//! - `planning`: answering a plan's ref questions, and an undo's wait for
//!   fresh probes
//!
//! Each submodule is more of `impl Actor`, with the same access to its
//! fields: the split is by subject, not a boundary. The rules that are
//! boundaries have modules of their own beside this one — `scans`,
//! `startup_cache`, `probe_traffic`, `sched`, `policy` — which the actor asks
//! and then acts on.

mod fetch;
mod jobs;
mod planning;
mod repos;

use self::jobs::{BatchRun, Settled};
use self::planning::UndoWait;
use crate::handle::{Cmd, Config, Event, ScanId};
use crate::policy::Reachability;
use crate::probe_traffic::ProbeTraffic;
use crate::scans::Scans;
use crate::sched::{Permits, Scheduler};
use crate::startup_cache::{Looked, StartupCache};
use git_scylla_core::{BatchId, Job, JobId, JobState, RepoId, RepoSnapshot};
use git_scylla_discovery::{DiscoveryError, RepoFound};
use git_scylla_probe::Probe;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

const CACHE_DEBOUNCE: Duration = Duration::from_secs(2);

const PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// What spawned work reports back to the actor. A probe's answer carries the
/// number it was started under, so an undo can tell one started after it was
/// asked for from one already in flight; an undo that has waited as long as
/// its re-probes could take is told so, and plans with what it has.
enum Internal {
    Found { scan: Option<ScanId>, found: RepoFound },
    WalkFinished { scan: Option<ScanId>, errors: Vec<DiscoveryError>, looked: Looked },
    Probed { snap: Box<RepoSnapshot>, started: u64 },
    JobFinished { id: JobId, outcome: Box<crate::runner::JobOutcome> },
    UndoExpired(u64),
}

/// Start the actor on a task of its own, taking commands from `cmd` and
/// announcing on `events`.
pub(crate) fn spawn(
    config: Config,
    probe: Arc<dyn Probe>,
    events: broadcast::Sender<Event>,
    cmd: mpsc::Receiver<Cmd>,
) -> tokio::task::JoinHandle<()> {
    let (actor, internal_rx) = Actor::new(config, probe, events);
    tokio::spawn(actor.run(cmd, internal_rx))
}

struct Actor {
    config: Config,
    probe: Arc<dyn Probe>,
    events: broadcast::Sender<Event>,
    internal: mpsc::Sender<Internal>,
    probe_slots: Arc<Semaphore>,

    snapshots: HashMap<RepoId, RepoSnapshot>,
    found: HashMap<RepoId, RepoFound>,
    jobs: HashMap<JobId, Job>,
    batches: HashMap<BatchId, BatchRun>,
    scans: Scans,
    undos: HashMap<u64, UndoWait>,

    sched: Scheduler,
    held: HashMap<JobId, Permits>,
    /// The parent of every job's cancellation token, batch or background, so
    /// that shutting down can cancel all of them at once.
    stopping: CancellationToken,
    traffic: ProbeTraffic,

    /// What the watcher's index holds, as last reported. Per repository,
    /// because one the index has not caught up with is not watched, whatever
    /// is covering the directory it sits in.
    watched: HashSet<RepoId>,

    background_done: VecDeque<JobId>,
    /// Whether this machine can reach anything, folded from finished fetches.
    network: Reachability,

    cache: StartupCache,

    next_job: u64,
    next_batch: u64,
    next_scan: u64,
    next_undo: u64,
    /// The number the next probe to start will carry back with its answer.
    next_probe: u64,
}

impl Actor {
    fn new(
        config: Config,
        probe: Arc<dyn Probe>,
        events: broadcast::Sender<Event>,
    ) -> (Self, mpsc::Receiver<Internal>) {
        let (internal, internal_rx) = mpsc::channel(4096);
        let sched = Scheduler::new(config.limits.clone());
        let probe_slots = Arc::new(Semaphore::new(config.limits.local.max(1)));
        let actor = Self {
            config,
            probe,
            events,
            internal,
            probe_slots,
            snapshots: HashMap::new(),
            found: HashMap::new(),
            jobs: HashMap::new(),
            batches: HashMap::new(),
            scans: Scans::new(),
            undos: HashMap::new(),
            sched,
            held: HashMap::new(),
            stopping: CancellationToken::new(),
            traffic: ProbeTraffic::new(PROBE_INTERVAL),
            watched: HashSet::new(),
            background_done: VecDeque::new(),
            network: Reachability::default(),
            cache: StartupCache::new(),
            next_job: 1,
            next_batch: 1,
            next_scan: 1,
            next_undo: 1,
            next_probe: 0,
        };
        (actor, internal_rx)
    }

    async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<Cmd>,
        mut internal_rx: mpsc::Receiver<Internal>,
    ) {
        let mut accepting = true;
        let mut cache_tick = tokio::time::interval(CACHE_DEBOUNCE);
        cache_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut period = self.check_period();
        let mut fetch_tick = tokio::time::interval(period);
        fetch_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            self.pump();
            // The fetch interval can change under a running engine, and a
            // period worked out once at start would honour a lowered one only
            // at the old pace. The new timer starts one period out rather
            // than at once, so changing the interval is never itself a check.
            if self.check_period() != period {
                period = self.check_period();
                fetch_tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
                fetch_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            }
            if !accepting && self.is_quiet() {
                // Last chance to write the cache before exit.
                self.flush_cache();
                break;
            }
            tokio::select! {
                _ = cache_tick.tick() => self.flush_cache(),
                _ = fetch_tick.tick(), if accepting => self.fetch_due(),
                cmd = cmd_rx.recv(), if accepting => match cmd {
                    Some(Cmd::Shutdown { cancel: true }) => {
                        accepting = false;
                        self.cancel_everything();
                    }
                    Some(Cmd::Shutdown { cancel: false }) | None => accepting = false,
                    Some(cmd) => self.on_cmd(cmd),
                },
                msg = internal_rx.recv() => match msg {
                    Some(msg) => self.on_internal(msg),
                    None => break,
                },
            }
        }
    }

    /// How often to look for repositories that are due: every `fetch_tick`,
    /// or every fetch interval when that is shorter, since a due repository
    /// otherwise waits for the next look. Never more often than every 50ms.
    fn check_period(&self) -> Duration {
        self.config.fetch_tick.min(self.config.fetch.interval).max(Duration::from_millis(50))
    }

    fn is_quiet(&self) -> bool {
        self.sched.is_idle() && self.traffic.is_idle() && self.scans.is_empty()
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::StartScan { roots, nested, reply } => {
                let _ = reply.send(self.start_scan(roots, nested));
            }
            Cmd::CancelScan { id } => self.scans.cancel(id),
            Cmd::Plan { action, sel, reply } => self.plan_action(action, sel, reply),
            Cmd::StartBatch { plan, origin, reply } => {
                let _ = reply.send(self.start_batch(plan, origin));
            }
            Cmd::CancelBatch { id } => self.cancel_batch(id),
            Cmd::RefreshRepo { id } => self.request_probe(&id),
            Cmd::Invalidate { what } => self.on_invalidation(what),
            Cmd::SetWatched { covered } => self.set_watched(covered),
            Cmd::SetFetchInterval { interval } => self.set_fetch_interval(interval),
            Cmd::Snapshot { reply } => {
                let _ = reply.send(self.sorted_snapshots());
            }
            Cmd::Watched { reply } => {
                let _ = reply.send(self.watched_rows());
            }
            Cmd::Network { reply } => {
                let _ = reply.send(self.network.verdict());
            }
            Cmd::Select { sel, reply } => {
                let _ = reply.send(self.select(&sel));
            }
            Cmd::JobLog { id, reply } => {
                let _ = reply.send(self.job_log(id));
            }
            Cmd::Shutdown { .. } => {}
            Cmd::PlanUndo { batch, reply } => self.plan_undo(batch, reply),
            Cmd::StartUndo { batch, plan, reply } => {
                let _ = reply.send(self.start_undo(batch, plan));
            }
            Cmd::BackgroundJobs { reply } => {
                let _ = reply.send(self.background_jobs());
            }
            Cmd::BatchStatus { id, reply } => {
                let _ = reply.send(self.batch_status(id));
            }
            Cmd::ScanStatus { id, reply } => {
                let _ = reply.send(self.scans.status(id));
            }
            Cmd::Jobs { batch, reply } => {
                let _ = reply.send(self.jobs_of(batch));
            }
        }
    }

    fn on_internal(&mut self, msg: Internal) {
        match msg {
            Internal::Found { scan, found } => self.found_repo(scan, found),
            Internal::WalkFinished { scan, errors, looked } => {
                self.walk_finished(scan, errors, looked)
            }
            Internal::Probed { snap, started } => self.probed(*snap, started),
            Internal::UndoExpired(id) => self.finish_undo(id),
            Internal::JobFinished { id, outcome } => self.job_finished(id, *outcome),
        }
    }

    /// Start whatever can start: the jobs the scheduler admits, then the
    /// probes owed to repositories no job is holding.
    fn pump(&mut self) {
        self.launch_jobs();
        self.start_probes();
    }

    /// Cancel every job, of every batch and none: the running ones through
    /// their tokens, the queued ones by never launching them. Cancel every
    /// scan too, as `CancelScan` does, or quitting waits out a whole walk.
    /// A cancelled scan removes no cached row, so the cache keeps every row
    /// the walk had not reached.
    ///
    /// The cache is written here as well as on exit, so that it holds the
    /// state at quit even when whoever is waiting for the exit gives up first.
    fn cancel_everything(&mut self) {
        self.stopping.cancel();
        self.scans.cancel_all();
        for ticket in self.sched.drain_queued(|_| true) {
            self.set_job_state(ticket.job, JobState::Cancelled);
            self.job_settled(ticket.job, &ticket.repo, Settled::NeverLaunched);
        }
        self.flush_cache();
    }

    fn sorted_snapshots(&self) -> Vec<RepoSnapshot> {
        let mut snaps: Vec<RepoSnapshot> = self.snapshots.values().cloned().collect();
        snaps.sort_by(|a, b| a.path.cmp(&b.path));
        snaps
    }

    /// The family `repo` belongs to, as discovery classified it. A repository
    /// the engine does not hold is its own.
    fn family_of<'a>(&'a self, repo: &'a RepoId) -> &'a RepoId {
        self.found.get(repo).map_or(repo, |f| f.kind.family(repo))
    }
}
