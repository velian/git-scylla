//! The actor: a single `tokio::task` owning every mutable map — snapshots,
//! jobs, batches, scans, the scheduler, probe bookkeeping.

use crate::plan::{plan, queries_for, Plan, PlanTemplate, RefAnswers};
use crate::policy::{
    after_attempt, due, manual_attempt, offline_attempt, Attempt, FetchPolicy, Policy,
    Reachability, Reached, BACKGROUND_FETCH,
};
use crate::probe_traffic::{ProbeTraffic, Why};
use crate::route::{KernelRoutes, Route};
use crate::runner::run_job;
use crate::sched::{Limits, Permits, Scheduler, Ticket};
use crate::Selection;
use git_scylla_core::{
    looks_offline, Action, Batch, BatchId, BatchSummary, FetchHealth, FetchSchedule, Job, JobId,
    JobOrigin, JobState, LogLine, Network, ProbeOutcome, RepoId, RepoKind, RepoSnapshot, Stream,
};
use git_scylla_discovery::{DiscoveryError, RepoFound, WalkOptions, Walked, Walker};
use git_scylla_probe::{GitCliProbe, Probe, ProbeRequest, RefQuery, RefRequest};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{broadcast, mpsc, oneshot, Semaphore};
use tokio_util::sync::CancellationToken;

const CACHE_DEBOUNCE: Duration = Duration::from_secs(2);

const PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// How many events a subscriber can fall behind by before it starts losing
/// them, oldest first, and is told so with `RecvError::Lagged`.
pub const EVENT_BACKLOG: usize = 4096;

/// How many settled scans the engine remembers the outcome of. Enough for a
/// caller that lost a `ScanDone` to ask about its own scan, which settled
/// moments ago; not a history anyone reads.
const SCAN_HISTORY: usize = 16;

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
#[cfg_attr(feature = "ts", ts(type = "number"))]
pub struct ScanId(pub u64);

impl std::fmt::Display for ScanId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "s{}", self.0)
    }
}

pub enum Cmd {
    StartScan { roots: Vec<PathBuf>, nested: bool, reply: oneshot::Sender<ScanId> },
    CancelScan { id: ScanId },
    Plan { action: Action, sel: Selection, reply: oneshot::Sender<Plan> },
    StartBatch { plan: Plan, origin: JobOrigin, reply: oneshot::Sender<BatchId> },
    CancelBatch { id: BatchId },
    RefreshRepo { id: RepoId },
    Invalidate { what: git_scylla_watch::Invalidation },
    SetWatched { covered: HashSet<RepoId> },
    SetFetchInterval { interval: Duration },
    Snapshot { reply: oneshot::Sender<Vec<RepoSnapshot>> },
    Watched { reply: oneshot::Sender<Vec<git_scylla_watch::Watched>> },
    Network { reply: oneshot::Sender<Network> },
    Select { sel: Selection, reply: oneshot::Sender<Vec<RepoId>> },
    JobLog { id: JobId, reply: oneshot::Sender<Vec<LogLine>> },
    Jobs { batch: BatchId, reply: oneshot::Sender<Vec<Job>> },
    BatchStatus { id: BatchId, reply: oneshot::Sender<BatchStatus> },
    ScanStatus { id: ScanId, reply: oneshot::Sender<ScanStatus> },
    PlanUndo { batch: BatchId, reply: oneshot::Sender<Plan> },
    StartUndo { batch: BatchId, plan: Plan, reply: oneshot::Sender<BatchId> },
    BackgroundJobs { reply: oneshot::Sender<Vec<Job>> },
    Shutdown { cancel: bool },
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "value")]
pub enum Event {
    ReposUpserted(Vec<RepoSnapshot>),
    ReposRemoved(Vec<RepoId>),
    ScanProgress {
        scan: ScanId,
        found: usize,
        probed: usize,
    },
    ScanDone {
        scan: ScanId,
        errors: Vec<DiscoveryError>,
    },
    JobStateChanged {
        id: JobId,
        batch: Option<BatchId>,
        origin: JobOrigin,
        repo: RepoId,
        state: JobState,
    },
    JobLogAppended {
        id: JobId,
        lines: Vec<LogLine>,
    },
    BatchDone {
        id: BatchId,
        summary: BatchSummary,
    },
    /// The verdict on this machine's network changed. While it is
    /// `Network::Down`, automatic fetching is held.
    NetworkChanged(Network),
    Lagged,
}

/// Where a batch stands, asked of the engine rather than learned from events.
///
/// For a caller that has been told events were dropped: the `BatchDone` it was
/// waiting for may have been one of them, and waiting on would be for ever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchStatus {
    /// Some of its jobs are still queued or running.
    Running,
    /// Every job has finished, and this is how the batch turned out — the
    /// same summary its `BatchDone` carried.
    Finished(BatchSummary),
    /// The engine never started this batch, or no longer keeps it.
    Unknown,
}

/// Where a scan stands, asked of the engine rather than learned from events.
/// The counterpart of [`BatchStatus`] for a lost `ScanDone`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanStatus {
    /// Still walking, or still waiting on a probe.
    Running,
    /// Settled, with the discovery errors its `ScanDone` carried.
    Settled(Vec<DiscoveryError>),
    /// The engine never started this scan, or settled so many since that it
    /// no longer remembers it.
    Unknown,
}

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

#[derive(Debug, Clone)]
pub struct Config {
    pub limits: Limits,
    pub policy: Policy,
    pub nested: bool,
    pub max_depth: Option<usize>,
    pub probe_timeout: Duration,
    pub extra_env: Vec<(OsString, OsString)>,
    pub fetch: FetchPolicy,
    /// The seam to the routing table. Swapped in tests for a machine whose
    /// network can be taken away without taking the test runner's away.
    pub routes: Arc<dyn Route>,
    pub fetch_tick: Duration,
    pub background_history: usize,
    pub cache: CacheMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheMode {
    #[default]
    Off,
    Read,
    ReadWrite,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            policy: Policy::default(),
            nested: false,
            max_depth: None,
            probe_timeout: Duration::from_secs(2),
            extra_env: Vec::new(),
            fetch: FetchPolicy::default(),
            routes: Arc::new(KernelRoutes),
            fetch_tick: Duration::from_secs(30),
            background_history: 200,
            cache: CacheMode::Off,
        }
    }
}

#[derive(Clone)]
pub struct EngineHandle {
    cmd: mpsc::Sender<Cmd>,
    events: broadcast::Sender<Event>,
}

#[derive(Debug, thiserror::Error)]
#[error("the engine has stopped")]
pub struct Gone;

impl EngineHandle {
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub async fn send(&self, cmd: Cmd) -> Result<(), Gone> {
        self.cmd.send(cmd).await.map_err(|_| Gone)
    }

    async fn ask<T>(&self, make: impl FnOnce(oneshot::Sender<T>) -> Cmd) -> Result<T, Gone> {
        let (tx, rx) = oneshot::channel();
        self.send(make(tx)).await?;
        rx.await.map_err(|_| Gone)
    }

    pub async fn start_scan(&self, roots: Vec<PathBuf>, nested: bool) -> Result<ScanId, Gone> {
        self.ask(|reply| Cmd::StartScan { roots, nested, reply }).await
    }

    pub async fn cancel_scan(&self, id: ScanId) -> Result<(), Gone> {
        self.send(Cmd::CancelScan { id }).await
    }

    pub async fn plan(&self, action: Action, sel: Selection) -> Result<Plan, Gone> {
        self.ask(|reply| Cmd::Plan { action, sel, reply }).await
    }

    pub async fn start_batch(&self, plan: Plan, origin: JobOrigin) -> Result<BatchId, Gone> {
        self.ask(|reply| Cmd::StartBatch { plan, origin, reply }).await
    }

    pub async fn cancel_batch(&self, id: BatchId) -> Result<(), Gone> {
        self.send(Cmd::CancelBatch { id }).await
    }

    pub async fn refresh_repo(&self, id: RepoId) -> Result<(), Gone> {
        self.send(Cmd::RefreshRepo { id }).await
    }

    /// The repositories a watcher can attribute a change to, replacing any
    /// earlier list. Only these are trusted to be current however old their
    /// snapshot is; an empty list means no watcher is running.
    pub async fn set_watched(&self, covered: Vec<RepoId>) -> Result<(), Gone> {
        self.send(Cmd::SetWatched { covered: covered.into_iter().collect() }).await
    }

    pub async fn set_fetch_interval(&self, interval: Duration) -> Result<(), Gone> {
        self.send(Cmd::SetFetchInterval { interval }).await
    }

    pub async fn invalidate(&self, what: git_scylla_watch::Invalidation) -> Result<(), Gone> {
        self.send(Cmd::Invalidate { what }).await
    }

    /// Every row, as the watcher indexes it: with the git directories
    /// discovery found for it.
    pub async fn watched(&self) -> Result<Vec<git_scylla_watch::Watched>, Gone> {
        self.ask(|reply| Cmd::Watched { reply }).await
    }

    pub async fn snapshot(&self) -> Result<Vec<RepoSnapshot>, Gone> {
        self.ask(|reply| Cmd::Snapshot { reply }).await
    }

    /// The current verdict on this machine's network. Also the answer to
    /// "why has nothing fetched", which a dropped `NetworkChanged` would
    /// otherwise leave the caller guessing at.
    pub async fn network(&self) -> Result<Network, Gone> {
        self.ask(|reply| Cmd::Network { reply }).await
    }

    pub async fn select(&self, sel: Selection) -> Result<Vec<RepoId>, Gone> {
        self.ask(|reply| Cmd::Select { sel, reply }).await
    }

    pub async fn job_log(&self, id: JobId) -> Result<Vec<LogLine>, Gone> {
        self.ask(|reply| Cmd::JobLog { id, reply }).await
    }

    pub async fn jobs(&self, batch: BatchId) -> Result<Vec<Job>, Gone> {
        self.ask(|reply| Cmd::Jobs { batch, reply }).await
    }

    pub async fn plan_undo(&self, batch: BatchId) -> Result<Plan, Gone> {
        self.ask(|reply| Cmd::PlanUndo { batch, reply }).await
    }

    pub async fn start_undo(&self, batch: BatchId, plan: Plan) -> Result<BatchId, Gone> {
        self.ask(|reply| Cmd::StartUndo { batch, plan, reply }).await
    }

    pub async fn background_jobs(&self) -> Result<Vec<Job>, Gone> {
        self.ask(|reply| Cmd::BackgroundJobs { reply }).await
    }

    /// Whether `id` has finished, and if so how it turned out. Needs no event
    /// to have been seen, so it is the answer for a subscriber that lagged.
    pub async fn batch_status(&self, id: BatchId) -> Result<BatchStatus, Gone> {
        self.ask(|reply| Cmd::BatchStatus { id, reply }).await
    }

    /// Whether `id` has settled, and if so with which discovery errors. Needs
    /// no event to have been seen, so it is the answer for a subscriber that
    /// lagged.
    pub async fn scan_status(&self, id: ScanId) -> Result<ScanStatus, Gone> {
        self.ask(|reply| Cmd::ScanStatus { id, reply }).await
    }

    pub async fn scan_to_completion(
        &self,
        roots: Vec<PathBuf>,
        nested: bool,
    ) -> Result<ScanOutcome, Gone> {
        let mut events = self.subscribe();
        let id = self.start_scan(roots, nested).await?;
        let errors = self.until_settled(id, &mut events).await?;
        Ok(ScanOutcome { snapshots: self.snapshot().await?, errors })
    }

    /// Wait for scan `id` to settle, on a subscription taken before it started.
    ///
    /// Told that events were dropped, it asks rather than waiting on: the
    /// `ScanDone` may have been one of them. A scan still running when asked
    /// settles later than the answer, so its event is still ahead.
    async fn until_settled(
        &self,
        id: ScanId,
        events: &mut broadcast::Receiver<Event>,
    ) -> Result<Vec<DiscoveryError>, Gone> {
        loop {
            match events.recv().await {
                Ok(Event::ScanDone { scan, errors }) if scan == id => return Ok(errors),
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => match self.scan_status(id).await? {
                    ScanStatus::Running => continue,
                    ScanStatus::Settled(errors) => return Ok(errors),
                    // Settled so long ago that its errors are forgotten. It
                    // has settled all the same, and that is what was asked.
                    ScanStatus::Unknown => return Ok(Vec::new()),
                },
                Err(broadcast::error::RecvError::Closed) => return Err(Gone),
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScanOutcome {
    pub snapshots: Vec<RepoSnapshot>,
    pub errors: Vec<DiscoveryError>,
}

pub struct Engine {
    handle: EngineHandle,
    task: tokio::task::JoinHandle<()>,
}

impl Engine {
    pub fn start(config: Config) -> Self {
        Self::with_probe(config, Arc::new(GitCliProbe::new()))
    }

    pub fn with_probe(config: Config, probe: Arc<dyn Probe>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let (event_tx, _) = broadcast::channel(EVENT_BACKLOG);
        let handle = EngineHandle { cmd: cmd_tx, events: event_tx.clone() };
        let (actor, internal_rx) = Actor::new(config, probe, event_tx);
        let task = tokio::spawn(actor.run(cmd_rx, internal_rx));
        Self { handle, task }
    }

    pub fn handle(&self) -> EngineHandle {
        self.handle.clone()
    }

    /// Stop, letting the jobs and scans already running finish first.
    pub async fn shutdown(self) {
        self.stop(false).await
    }

    /// Stop, cancelling every job that has not finished: the queued ones never
    /// start, and the running ones have their process groups killed. Running
    /// scans are cancelled too, keeping the cached rows they had not reached.
    /// What an application that is quitting wants, since nobody will be left
    /// to read what a job or a scan that carried on would say.
    pub async fn cancel_and_shutdown(self) {
        self.stop(true).await
    }

    /// Both ways of stopping are the one path through the actor: stop
    /// accepting commands, wait until nothing is running, write the startup
    /// cache, exit. `cancel` only changes what the wait is for — process
    /// groups dying rather than jobs finishing, walks stopping rather than
    /// running to the end.
    async fn stop(self, cancel: bool) {
        let Engine { handle, task } = self;
        let _ = handle.send(Cmd::Shutdown { cancel }).await;
        drop(handle);
        let _ = task.await;
    }
}

struct ScanRun {
    stop: Arc<AtomicBool>,
    walk_done: bool,
    looked: Looked,
    errors: Vec<DiscoveryError>,
    accepted: HashSet<RepoId>,
    pending: HashSet<RepoId>,
}

impl ScanRun {
    fn settled(&self) -> bool {
        self.walk_done && self.pending.is_empty()
    }

    fn probed(&self) -> usize {
        self.accepted.len() - self.pending.len()
    }
}

/// An undo plan waiting for the repositories its batch touched to be probed
/// again.
///
/// Undo is only safe while a repository is where the job left it, and the
/// snapshot the engine already holds can be from before anything moved it —
/// nothing tells the engine about a commit made outside it unless a watcher
/// happens to be running. So the plan is built only from probes started after
/// it was asked for.
struct UndoWait {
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

struct BatchRun {
    batch: Batch,
    cancel: CancellationToken,
    outstanding: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    Ran,
    NotStarted,
    NeverLaunched,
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
    scans: HashMap<ScanId, ScanRun>,
    undos: HashMap<u64, UndoWait>,
    /// The most recent settled scans and their errors, oldest first.
    settled_scans: VecDeque<(ScanId, Vec<DiscoveryError>)>,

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

    scan_settled: bool,
    background_done: VecDeque<JobId>,
    /// Whether this machine can reach anything, folded from finished fetches.
    network: Reachability,

    from_cache: HashSet<RepoId>,
    cache_served: bool,
    cache_dirty: bool,
    cache_roots: Vec<PathBuf>,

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
            scans: HashMap::new(),
            undos: HashMap::new(),
            settled_scans: VecDeque::new(),
            sched,
            held: HashMap::new(),
            stopping: CancellationToken::new(),
            traffic: ProbeTraffic::new(PROBE_INTERVAL),
            watched: HashSet::new(),
            scan_settled: false,
            background_done: VecDeque::new(),
            network: Reachability::default(),
            from_cache: HashSet::new(),
            cache_served: false,
            cache_dirty: false,
            cache_roots: Vec::new(),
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
                self.serve_cache(&roots);
                let id = ScanId(self.next_scan);
                self.next_scan += 1;
                let walker = Walker::new(roots).options(WalkOptions {
                    nested: nested || self.config.nested,
                    max_depth: self.config.max_depth,
                });
                let stop = walker.cancel_flag();
                self.scans.insert(
                    id,
                    ScanRun {
                        stop,
                        walk_done: false,
                        looked: Looked::default(),
                        errors: Vec::new(),
                        accepted: HashSet::new(),
                        pending: HashSet::new(),
                    },
                );

                let (found_tx, mut found_rx) = mpsc::unbounded_channel();
                let internal = self.internal.clone();
                let walk = tokio::task::spawn_blocking(move || {
                    let walked = walker.walk(found_tx);
                    let looked = Looked::after(&walked);
                    (walked.errors, looked)
                });
                tokio::spawn(async move {
                    while let Some(f) = found_rx.recv().await {
                        if internal
                            .send(Internal::Found { scan: Some(id), found: f })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    let (errors, looked) = match walk.await {
                        Ok(walked) => walked,
                        Err(e) => (
                            vec![DiscoveryError::Unreadable {
                                path: PathBuf::new(),
                                reason: format!("the walk task failed: {e}"),
                            }],
                            Looked::default(),
                        ),
                    };
                    let _ = internal
                        .send(Internal::WalkFinished { scan: Some(id), errors, looked })
                        .await;
                });
                let _ = reply.send(id);
            }

            Cmd::CancelScan { id } => {
                if let Some(scan) = self.scans.get(&id) {
                    scan.stop.store(true, Ordering::Relaxed);
                }
            }

            Cmd::Plan { action, sel, reply } => {
                let now = SystemTime::now();
                self.observe_route(now);
                let snaps = self.sorted_snapshots();
                let t =
                    plan(&action, &snaps, &sel, now, &self.config.policy, self.network.routable());
                self.spawn_resolve(t, snaps, reply);
            }

            Cmd::StartBatch { plan, origin, reply } => {
                let id = self.start_batch(plan, origin);
                let _ = reply.send(id);
            }

            Cmd::CancelBatch { id } => self.cancel_batch(id),

            Cmd::RefreshRepo { id } => self.request_probe(&id),

            Cmd::Invalidate { what } => self.on_invalidation(what),

            Cmd::SetWatched { covered } => {
                self.watched = covered;
                let moved: Vec<RepoSnapshot> = self
                    .snapshots
                    .values_mut()
                    .filter(|s| s.watched != self.watched.contains(&s.id))
                    .map(|s| {
                        s.watched = !s.watched;
                        s.clone()
                    })
                    .collect();
                if !moved.is_empty() {
                    self.emit(Event::ReposUpserted(moved));
                }
            }

            Cmd::SetFetchInterval { interval } => {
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

            Cmd::Snapshot { reply } => {
                let _ = reply.send(self.sorted_snapshots());
            }

            Cmd::Watched { reply } => {
                let watched = self
                    .sorted_snapshots()
                    .into_iter()
                    .filter_map(|s| self.watched_as(s))
                    .collect();
                let _ = reply.send(watched);
            }

            Cmd::Network { reply } => {
                let _ = reply.send(self.network.verdict());
            }

            Cmd::Select { sel, reply } => {
                let mut matched: Vec<&RepoSnapshot> =
                    self.snapshots.values().filter(|s| sel.contains(s)).collect();
                matched.sort_by(|a, b| a.path.cmp(&b.path));
                let _ = reply.send(matched.into_iter().map(|s| s.id.clone()).collect());
            }

            Cmd::JobLog { id, reply } => {
                let log = self.jobs.get(&id).map(|j| j.log.clone()).unwrap_or_default();
                let _ = reply.send(log);
            }

            Cmd::Shutdown { .. } => {}

            Cmd::PlanUndo { batch, reply } => self.plan_undo(batch, reply),

            Cmd::StartUndo { batch, plan, reply } => {
                let id = self.start_batch(plan, JobOrigin::User);
                if let Some(run) = self.batches.get_mut(&id) {
                    run.batch.undoes = Some(batch);
                }
                let _ = reply.send(id);
            }

            Cmd::BackgroundJobs { reply } => {
                let jobs: Vec<Job> = self
                    .background_done
                    .iter()
                    .filter_map(|id| self.jobs.get(id).cloned())
                    .collect();
                let _ = reply.send(jobs);
            }

            Cmd::BatchStatus { id, reply } => {
                let status = match self.batches.get(&id) {
                    None => BatchStatus::Unknown,
                    Some(run) if run.outstanding > 0 => BatchStatus::Running,
                    Some(run) => BatchStatus::Finished(self.summary(run)),
                };
                let _ = reply.send(status);
            }

            Cmd::ScanStatus { id, reply } => {
                let status = if self.scans.contains_key(&id) {
                    ScanStatus::Running
                } else {
                    self.settled_scans
                        .iter()
                        .find(|(scan, _)| *scan == id)
                        .map_or(ScanStatus::Unknown, |(_, errors)| {
                            ScanStatus::Settled(errors.clone())
                        })
                };
                let _ = reply.send(status);
            }

            Cmd::Jobs { batch, reply } => {
                let mut jobs: Vec<Job> = self
                    .batches
                    .get(&batch)
                    .map(|b| {
                        b.batch.jobs.iter().filter_map(|id| self.jobs.get(id).cloned()).collect()
                    })
                    .unwrap_or_default();
                jobs.sort_by_key(|j| j.id);
                let _ = reply.send(jobs);
            }
        }
    }

    fn start_batch(&mut self, plan: Plan, origin: JobOrigin) -> BatchId {
        let id = BatchId(self.next_batch);
        self.next_batch += 1;
        let cancel = self.stopping.child_token();
        let mut job_ids = Vec::new();

        // A plan with no template is an undo with nothing to undo. Its skips
        // have no action to be recorded against, and the sheet showed them.
        if let Some(template) = &plan.action {
            for (repo, why) in &plan.skipped {
                let job_id = self.alloc_job();
                let job = Job::skipped(
                    job_id,
                    Some(id),
                    origin,
                    repo.clone(),
                    template.clone(),
                    why.clone(),
                );
                self.announce(&job);
                self.jobs.insert(job_id, job);
                job_ids.push(job_id);
            }
        }

        let mut outstanding = 0;
        for (repo, action) in &plan.eligible {
            let job_id = self.alloc_job();
            let mut job = Job::queued(job_id, Some(id), origin, repo.clone(), action.clone());
            job.branch_before =
                self.snapshots.get(repo).and_then(|s| s.branch()).map(str::to_string);
            self.enqueue(job, action.is_network());
            job_ids.push(job_id);
            outstanding += 1;
        }

        self.batches.insert(
            id,
            BatchRun {
                batch: Batch {
                    id,
                    action: plan.action.clone(),
                    origin,
                    jobs: job_ids,
                    started_at: SystemTime::now(),
                    finished_at: None,
                    undoes: None,
                },
                cancel,
                outstanding,
            },
        );
        if outstanding == 0 {
            self.finish_batch(id);
        }
        id
    }

    fn ref_requests(&self, t: &PlanTemplate) -> Vec<(RefQuery, Vec<RepoId>, Vec<RefRequest>)> {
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

    fn spawn_resolve(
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
    fn plan_undo(&mut self, batch: BatchId, reply: oneshot::Sender<Plan>) {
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
    fn undo_bound(&self) -> Duration {
        let slots = self.config.limits.local.max(1);
        let waves = self.traffic.owed().div_ceil(slots) + 1;
        self.config.probe_timeout.saturating_mul(u32::try_from(waves).unwrap_or(u32::MAX))
    }

    /// Plan undo `id` from the snapshots probed since it was asked for. A
    /// repository still waiting has no such snapshot, and is skipped as stale.
    fn finish_undo(&mut self, id: u64) {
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
    fn undo_probed(&mut self, repo: &RepoId, started: u64) {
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

    fn fetch_due(&mut self) {
        let now = SystemTime::now();
        // Before anything that might skip the tick: the verdict is also what
        // the user is shown, and it must not go stale because fetching is off.
        self.observe_route(now);

        if !self.scan_settled || !self.config.fetch.enabled {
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

    /// Ask the routing table, which costs nothing and answers for the whole
    /// machine. Asked before anything is spawned: with no route nothing runs,
    /// so nothing fails, so there is no failure to attribute to a repository.
    fn observe_route(&mut self, now: SystemTime) {
        let exists = self.config.routes.exists();
        self.observe_network(|n| n.saw_route(now, exists));
    }

    /// Change the network verdict, and say so if what the user is told about
    /// it changed. The one place `NetworkChanged` is emitted.
    fn observe_network(&mut self, see: impl FnOnce(&mut Reachability)) {
        let before = self.network.verdict().outage();
        see(&mut self.network);
        let after = self.network.verdict();
        if after.outage() != before {
            self.emit(Event::NetworkChanged(after));
        }
    }

    fn user_batch_in_flight(&self) -> bool {
        self.batches.values().any(|b| b.batch.origin == JobOrigin::User && b.outstanding > 0)
    }

    /// Has any member of `family` a job that has not finished?
    fn queued_for_family(&self, family: &RepoId) -> bool {
        self.jobs.values().any(|j| !j.state.is_terminal() && self.family_of(&j.repo) == family)
    }

    fn start_background_fetch(&mut self, repo: RepoId) {
        let id = self.alloc_job();
        let job = Job::queued(id, None, JobOrigin::Background, repo, BACKGROUND_FETCH);
        self.enqueue(job, true);
    }

    fn announce(&self, job: &Job) {
        self.emit(Event::JobStateChanged {
            id: job.id,
            batch: job.batch,
            origin: job.origin,
            repo: job.repo.clone(),
            state: job.state.clone(),
        });
    }

    fn enqueue(&mut self, job: Job, network: bool) {
        self.announce(&job);
        let ticket = Ticket {
            job: job.id,
            repo: job.repo.clone(),
            family: self.family_of(&job.repo).clone(),
            host: self.host_of(&job.repo),
            class: job.origin,
            network,
        };
        self.jobs.insert(job.id, job);
        self.sched.enqueue(ticket);
    }

    fn record_fetch(&mut self, job: &Job) {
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
        self.cache_dirty = true;
        // The member that ran is re-probed and announced anyway; the others
        // would otherwise show the old fetch until their next probe.
        let others: Vec<RepoSnapshot> = shared.into_iter().filter(|s| s.id != job.repo).collect();
        if !others.is_empty() {
            self.emit(Event::ReposUpserted(others));
        }
    }

    fn evict_background(&mut self, id: JobId) {
        self.background_done.push_back(id);
        while self.background_done.len() > self.config.background_history {
            if let Some(old) = self.background_done.pop_front() {
                self.jobs.remove(&old);
            }
        }
    }

    fn serve_cache(&mut self, roots: &[PathBuf]) {
        self.cache_roots = roots.to_vec();
        if self.config.cache == CacheMode::Off || self.cache_served {
            return;
        }
        self.cache_served = true;
        let Some(cache) = git_scylla_store::Cache::load_for(roots) else { return };
        if cache.repos.is_empty() {
            return;
        }
        let mut repos = cache.repos;
        for snap in &mut repos {
            snap.from_cache = true;
            self.from_cache.insert(snap.id.clone());
            self.snapshots.insert(snap.id.clone(), snap.clone());
        }
        tracing::debug!(rows = repos.len(), "served the startup cache");
        self.emit(Event::ReposUpserted(repos));
    }

    fn flush_cache(&mut self) {
        if self.config.cache != CacheMode::ReadWrite
            || !self.cache_dirty
            || self.cache_roots.is_empty()
        {
            return;
        }
        self.cache_dirty = false;
        // Rows still from the cache go back as they were read. Nothing has
        // looked where they are, so this file is the only record of them —
        // their fetch health included — and leaving them out would lose it
        // as surely as removing them.
        let repos: Vec<RepoSnapshot> = self.snapshots.values().cloned().collect();
        if let Err(e) =
            git_scylla_store::Cache::new(self.cache_roots.clone(), repos, SystemTime::now()).save()
        {
            tracing::warn!(%e, "could not write the startup cache");
        }
    }

    fn on_invalidation(&mut self, what: git_scylla_watch::Invalidation) {
        use git_scylla_watch::Invalidation;
        match what {
            Invalidation::Repos(ids) => {
                for id in ids {
                    // Ignored for a repository the engine no longer holds.
                    if self.found.contains_key(&id) {
                        self.traffic.note(&id, Why::Observed);
                    }
                }
            }
            Invalidation::Gone(ids) => self.remove_repos(ids),
            Invalidation::Discover(path) => self.discover(path),
            // The backend lost history, so nothing says which repositories
            // changed: every one the engine holds is owed a definite probe,
            // through the same path as any other, so one holding a job is
            // probed once the job finishes. No walk: re-probing is the whole
            // of what is owed, and a walk per repository would be a walker
            // apiece to say so.
            Invalidation::Rescan => {
                let known: Vec<RepoId> = self.found.keys().cloned().collect();
                for id in &known {
                    self.request_probe(id);
                }
            }
        }
    }

    fn remove_repos(&mut self, ids: Vec<RepoId>) {
        let removed: Vec<RepoId> = ids
            .into_iter()
            .filter(|id| {
                let busy = self.sched.is_busy(id);
                if !busy {
                    self.snapshots.remove(id);
                    self.from_cache.remove(id);
                    self.found.remove(id);
                    self.traffic.forget(id);
                }
                !busy
            })
            .collect();
        if !removed.is_empty() {
            self.cache_dirty = true;
            self.emit(Event::ReposRemoved(removed));
        }
    }

    fn discover(&mut self, path: PathBuf) {
        let walker = Walker::new(vec![path])
            .options(WalkOptions { nested: self.config.nested, max_depth: self.config.max_depth });
        let (found_tx, mut found_rx) = mpsc::unbounded_channel();
        let internal = self.internal.clone();
        let walk = tokio::task::spawn_blocking(move || walker.walk(found_tx));
        tokio::spawn(async move {
            while let Some(f) = found_rx.recv().await {
                if internal.send(Internal::Found { scan: None, found: f }).await.is_err() {
                    return;
                }
            }
            let errors = walk.await.map(|walked| walked.errors).unwrap_or_default();
            // Only a scan removes cached rows, so there is nothing to vouch for.
            let looked = Looked::default();
            let _ = internal.send(Internal::WalkFinished { scan: None, errors, looked }).await;
        });
    }

    fn sorted_snapshots(&self) -> Vec<RepoSnapshot> {
        let mut snaps: Vec<RepoSnapshot> = self.snapshots.values().cloned().collect();
        snaps.sort_by(|a, b| a.path.cmp(&b.path));
        snaps
    }

    /// How the watcher should index a row.
    ///
    /// A linked worktree's git directory is wherever discovery found it, so
    /// a row restored from the cache and not yet found again is left out: no
    /// change to it can be attributed until it is.
    fn watched_as(&self, s: RepoSnapshot) -> Option<git_scylla_watch::Watched> {
        use git_scylla_watch::Watched;
        let found = self.found.get(&s.id);
        Some(match &s.kind {
            RepoKind::Bare => Watched::bare(s.id, s.path),
            RepoKind::Worktree { .. } => {
                Watched::linked(s.id, s.path, found?.per_worktree_dir.clone())
            }
            RepoKind::Normal | RepoKind::Submodule { .. } => Watched::checkout(s.id, s.path),
        })
    }

    /// The family `repo` belongs to, as discovery classified it. A repository
    /// the engine does not hold is its own.
    fn family_of<'a>(&'a self, repo: &'a RepoId) -> &'a RepoId {
        self.found.get(repo).map_or(repo, |f| f.kind.family(repo))
    }

    fn host_of(&self, repo: &RepoId) -> Option<String> {
        let snap = self.snapshots.get(repo)?;
        let preferred = snap.upstream.as_ref().map(|u| u.remote.as_str()).unwrap_or("origin");
        snap.remotes
            .iter()
            .find(|r| r.name == preferred)
            .or_else(|| snap.remotes.first())
            .and_then(|r| r.host.clone())
    }

    fn cancel_batch(&mut self, id: BatchId) {
        let Some(run) = self.batches.get(&id) else { return };
        run.cancel.cancel();
        let queued =
            self.sched.drain_queued(|t| self.jobs.get(&t.job).and_then(|j| j.batch) == Some(id));
        for ticket in queued {
            self.set_job_state(ticket.job, JobState::Cancelled);
            self.job_settled(ticket.job, &ticket.repo, Settled::NeverLaunched);
        }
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
        for scan in self.scans.values() {
            scan.stop.store(true, Ordering::Relaxed);
        }
        for ticket in self.sched.drain_queued(|_| true) {
            self.set_job_state(ticket.job, JobState::Cancelled);
            self.job_settled(ticket.job, &ticket.repo, Settled::NeverLaunched);
        }
        self.flush_cache();
    }

    fn alloc_job(&mut self) -> JobId {
        let id = JobId(self.next_job);
        self.next_job += 1;
        id
    }

    fn pump(&mut self) {
        for launch in self.sched.launchable() {
            let Some(job) = self.jobs.get(&launch.job) else {
                self.sched.finished(&launch.repo);
                continue;
            };
            let (id, repo, action) = (job.id, job.repo.clone(), job.action.clone());
            let Some(found) = self.found.get(&repo).cloned() else {
                self.set_job_state(id, JobState::Failed { code: -1 });
                self.job_settled(id, &repo, Settled::NotStarted);
                continue;
            };
            let cancel = job
                .batch
                .and_then(|b| self.batches.get(&b))
                .map(|b| b.cancel.clone())
                .unwrap_or_else(|| self.stopping.child_token());

            self.held.insert(id, launch.permits);
            self.set_job_state(id, JobState::Running);
            if let Some(j) = self.jobs.get_mut(&id) {
                j.started_at = Some(SystemTime::now());
            }

            let internal = self.internal.clone();
            let env = self.config.extra_env.clone();
            let timeout = self.config.limits.deadline_for(&action);
            tokio::spawn(async move {
                let outcome = run_job(&found.path, &action, timeout, &cancel, &env).await;
                let _ =
                    internal.send(Internal::JobFinished { id, outcome: Box::new(outcome) }).await;
            });
        }

        let can_start = |r: &RepoId| !self.sched.is_busy(r) && self.found.contains_key(r);
        for repo in self.traffic.take_ready(Instant::now(), can_start) {
            self.spawn_probe(&repo);
        }
    }

    fn request_probe(&mut self, repo: &RepoId) {
        if !self.found.contains_key(repo) {
            return;
        }
        self.traffic.note(repo, Why::Definite);
    }

    fn spawn_probe(&mut self, repo: &RepoId) {
        let Some(found) = self.found.get(repo).cloned() else {
            self.traffic.finished(repo);
            return;
        };
        let (probe, internal, slots) =
            (Arc::clone(&self.probe), self.internal.clone(), Arc::clone(&self.probe_slots));
        let timeout = self.config.probe_timeout;
        let started = self.next_probe;
        self.next_probe += 1;
        tokio::spawn(async move {
            let _permit = slots.acquire().await.expect("probe semaphore");
            // The timeout runs from here, not from the request: a probe
            // waiting for a slot has not started. The probe is told its
            // deadline, and is also held to it, so no probe holds a slot for
            // longer than one timeout whether or not it honours the deadline.
            let deadline = Instant::now() + timeout;
            let (id, kind) = (found.id.clone(), found.kind.clone());
            let snap = tokio::time::timeout_at(
                deadline.into(),
                probe.probe(ProbeRequest { found, deadline }),
            )
            .await
            .unwrap_or_else(|_| {
                RepoSnapshot::failed(id, kind, SystemTime::now(), ProbeOutcome::Timeout)
            });
            let _ = internal.send(Internal::Probed { snap: Box::new(snap), started }).await;
        });
    }

    fn on_internal(&mut self, msg: Internal) {
        match msg {
            Internal::Found { scan, found } => {
                let id = found.id.clone();
                self.found.insert(id.clone(), found);
                if let Some(run) = scan.and_then(|s| self.scans.get_mut(&s)) {
                    run.accepted.insert(id.clone());
                    run.pending.insert(id.clone());
                }
                self.request_probe(&id);
                if let Some(scan) = scan {
                    self.emit_scan_progress(scan);
                }
            }

            Internal::WalkFinished { scan, errors, looked } => {
                for e in &errors {
                    tracing::debug!(error = %e, "discovery");
                }
                if let Some(run) = scan.and_then(|s| self.scans.get_mut(&s)) {
                    run.walk_done = true;
                    run.looked = looked;
                    run.errors = errors;
                }
                self.settle_scans();
            }

            Internal::Probed { snap, started } => {
                self.traffic.finished(&snap.id);
                let mut snap = *snap;
                let snap_id = snap.id.clone();
                let waiting: Vec<ScanId> = self
                    .scans
                    .iter_mut()
                    .filter_map(|(id, run)| run.pending.remove(&snap.id).then_some(*id))
                    .collect();
                // A probe can still be running when its repository is reported
                // gone: deleting a directory touches the worktree, which asks
                // for a re-probe, before the git directory goes. Its answer is
                // about a repository the engine no longer holds, and storing it
                // would put back a row that every job would fail on. A scan
                // waiting on it has still had its answer, so it may settle.
                if self.found.contains_key(&snap.id) {
                    self.from_cache.remove(&snap.id);
                    snap.fetch =
                        carried_health(self.snapshots.get(&snap.id), snap.fetch, &snap.outcome);
                    snap.watched = self.watched.contains(&snap.id);
                    self.snapshots.insert(snap.id.clone(), snap.clone());
                    self.cache_dirty = true;
                    self.emit(Event::ReposUpserted(vec![snap]));
                }
                for scan in waiting {
                    self.emit_scan_progress(scan);
                }
                self.settle_scans();
                self.undo_probed(&snap_id, started);
            }

            Internal::UndoExpired(id) => self.finish_undo(id),

            Internal::JobFinished { id, outcome } => {
                let Some(job) = self.jobs.get_mut(&id) else { return };
                let repo = job.repo.clone();
                job.steps = outcome.steps;
                job.head_before = outcome.head_before;
                job.head_after = outcome.head_after;
                job.finished_at = Some(SystemTime::now());
                let lines = outcome.log;
                if !lines.is_empty() {
                    job.log.extend(lines.iter().cloned());
                    self.emit(Event::JobLogAppended { id, lines });
                }
                self.set_job_state(id, outcome.state);
                if let Some(job) = self.jobs.get(&id).cloned() {
                    self.record_fetch(&job);
                    if job.origin == JobOrigin::Background {
                        self.evict_background(id);
                    }
                }
                self.job_settled(id, &repo, Settled::Ran);
            }
        }
    }

    fn job_settled(&mut self, id: JobId, repo: &RepoId, settled: Settled) {
        self.held.remove(&id);
        match settled {
            Settled::Ran => {
                self.sched.finished(repo);
                // A job can change what the whole family shares: a fetch moves
                // the remote refs, a branch or stash the local ones. A member
                // with a job of its own in flight is probed once that finishes.
                let family = self.family_of(repo).clone();
                let members: Vec<RepoId> = self
                    .found
                    .iter()
                    .filter(|(id, f)| *id == repo || f.kind.family(id) == &family)
                    .map(|(id, _)| id.clone())
                    .collect();
                for member in members {
                    self.request_probe(&member);
                }
            }
            Settled::NotStarted => self.sched.finished(repo),
            Settled::NeverLaunched => {}
        }
        if let Some(batch_id) = self.jobs.get(&id).and_then(|j| j.batch) {
            if let Some(run) = self.batches.get_mut(&batch_id) {
                run.outstanding = run.outstanding.saturating_sub(1);
                if run.outstanding == 0 {
                    self.finish_batch(batch_id);
                }
            }
        }
    }

    fn finish_batch(&mut self, id: BatchId) {
        let Some(run) = self.batches.get_mut(&id) else { return };
        run.batch.finished_at = Some(SystemTime::now());
        let Some(run) = self.batches.get(&id) else { return };
        let summary = self.summary(run);
        self.emit(Event::BatchDone { id, summary });
    }

    /// How a batch turned out so far. The one place a summary is worked out,
    /// so a batch asked about agrees with the `BatchDone` it announced.
    fn summary(&self, run: &BatchRun) -> BatchSummary {
        let duration = run.batch.duration().unwrap_or_default();
        let jobs = run.batch.jobs.iter().filter_map(|j| self.jobs.get(j));
        BatchSummary::of(jobs, duration)
    }

    fn set_job_state(&mut self, id: JobId, state: JobState) {
        if let Some(job) = self.jobs.get_mut(&id) {
            job.state = state.clone();
            if state.is_terminal() && job.finished_at.is_none() {
                job.finished_at = Some(SystemTime::now());
            }
            let (repo, batch, origin) = (job.repo.clone(), job.batch, job.origin);
            self.emit(Event::JobStateChanged { id, batch, origin, repo, state });
        }
    }

    fn emit_scan_progress(&self, scan: ScanId) {
        if let Some(run) = self.scans.get(&scan) {
            self.emit(Event::ScanProgress {
                scan,
                found: run.accepted.len(),
                probed: run.probed(),
            });
        }
    }

    fn settle_scans(&mut self) {
        let done: Vec<ScanId> =
            self.scans.iter().filter(|(_, r)| r.settled()).map(|(id, _)| *id).collect();
        for id in done {
            let Some(run) = self.scans.remove(&id) else { continue };
            // A cancelled walk may have stopped anywhere, and from here one cut
            // short cannot be told from one that had already finished.
            let looked =
                if run.stop.load(Ordering::Relaxed) { Looked::default() } else { run.looked };
            let unconfirmed: Vec<RepoId> = self
                .from_cache
                .iter()
                .filter(|id| self.snapshots.get(*id).is_some_and(|s| looked.covers(&s.path)))
                .cloned()
                .collect();
            if !unconfirmed.is_empty() {
                self.remove_repos(unconfirmed);
            }
            let errors = run.errors;
            self.scan_settled = true;
            self.settled_scans.push_back((id, errors.clone()));
            if self.settled_scans.len() > SCAN_HISTORY {
                self.settled_scans.pop_front();
            }
            self.emit(Event::ScanDone { scan: id, errors });
        }
    }
}

/// Where a scan's walk looked, thoroughly enough that a cached row it did not
/// find there can be taken to be gone.
///
/// Only such a row may be removed. Anywhere else, not finding a repository
/// says nothing about it — a drive that is not mounted, a directory the walk
/// could not read — and removing its row would throw away the one record of
/// it, fetch health included, on the strength of not having looked.
#[derive(Debug, Default)]
struct Looked {
    /// The roots the walk could open, canonical, as the rows' paths are.
    roots: Vec<PathBuf>,
    /// Directories under them that it could not read.
    unread: Vec<PathBuf>,
}

impl Looked {
    /// What a finished walk vouches for.
    fn after(walked: &Walked) -> Self {
        // Past its limit the walk counts unreadable directories without
        // naming them, and one could be anywhere.
        if walked.errors.iter().any(|e| matches!(e, DiscoveryError::MoreUnreadable(_))) {
            return Self::default();
        }
        let unread = walked
            .errors
            .iter()
            .filter_map(|e| match e {
                DiscoveryError::Unreadable { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        Self { roots: walked.roots.clone(), unread }
    }

    fn covers(&self, path: &Path) -> bool {
        self.roots.iter().any(|r| path.starts_with(r))
            && !self.unread.iter().any(|d| path.starts_with(d))
    }
}

/// The fetch health a newly probed repository should carry.
///
/// Fetch health is the engine's, built up over fetches; a probe only says
/// where it starts and when it has to stop. A probe that did not succeed says
/// neither — a failed snapshot reads as having no remotes because nothing was
/// read, not because there are none — so it keeps whatever was there. Taking
/// it at its word would drop a quarantine the user is meant to lift by hand.
fn carried_health(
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

#[cfg(test)]
mod tests {
    use super::*;
    use git_scylla_core::SkipReason;

    /// A plan that skips `n` repositories: a batch that finishes the moment it
    /// starts, after one event per row, with no repository on disk.
    fn skipping(n: usize) -> Plan {
        Plan {
            action: Some(Action::Fetch { prune: false, tags: false }),
            eligible: Vec::new(),
            skipped: (0..n)
                .map(|i| (RepoId::from_canonical(format!("/nowhere/r{i}")), SkipReason::NoRemote))
                .collect(),
            considered: n,
            warning: None,
        }
    }

    #[tokio::test]
    async fn a_scan_whose_settling_was_missed_still_completes() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Engine::start(Config::default());
        let h = engine.handle();
        let mut events = h.subscribe();
        let id = h.start_scan(vec![tmp.path().to_path_buf()], false).await.unwrap();
        while h.scan_status(id).await.unwrap() == ScanStatus::Running {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // More events than the channel holds, all after the scan's `ScanDone`,
        // so a subscriber that has not read yet loses it.
        h.start_batch(skipping(EVENT_BACKLOG + 1), JobOrigin::User).await.unwrap();

        let waited = h.until_settled(id, &mut events);
        let errors = tokio::time::timeout(Duration::from_secs(10), waited)
            .await
            .expect("the wait never learned that the scan had settled")
            .unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        engine.shutdown().await;
    }
}
