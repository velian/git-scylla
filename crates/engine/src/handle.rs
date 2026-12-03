//! The engine's public face: the commands it takes, the events it announces,
//! and the handle every caller holds. The actor that answers them is in
//! `engine`.

use crate::plan::Plan;
use crate::policy::{FetchPolicy, Policy};
use crate::route::{KernelRoutes, Route};
use crate::sched::Limits;
use crate::Selection;
use git_scylla_core::{
    Action, BatchId, BatchSummary, Job, JobId, JobOrigin, JobState, LogLine, Network, RepoId,
    RepoSnapshot,
};
use git_scylla_discovery::DiscoveryError;
use git_scylla_probe::{GitCliProbe, Probe};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};

/// How many events a subscriber can fall behind by before it starts losing
/// them, oldest first, and is told so with `RecvError::Lagged`.
pub const EVENT_BACKLOG: usize = 4096;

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
        let task = crate::engine::spawn(config, probe, event_tx, cmd_rx);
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
