//! Undo.

use git_scylla_core::{
    Action, JobOrigin, JobState, PullMode, RepoId, RepoSnapshot, ResetMode, SkipReason,
};
use git_scylla_engine::{Config, Engine, EngineHandle, Event, Limits, Plan, Policy, Selection};
use git_scylla_probe::{
    BoxFuture, GitCliProbe, Probe, ProbeRequest, RefAnswer, RefError, RefQuery, RefRequest,
};
use git_scylla_testkit::{git, hermetic_env};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};

fn world(dir: &Path, n: usize) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let (repos, scratch) = (dir.join("repos"), dir.join("scratch"));
    for p in [&repos, &scratch] {
        std::fs::create_dir_all(p).unwrap();
    }
    git(&dir, &["init", "--bare", "-b", "main", "origin.git"]);
    let origin = dir.join("origin.git");
    git(&scratch, &["clone", origin.to_str().unwrap(), "seed"]);
    let seed = scratch.join("seed");
    std::fs::write(seed.join("a.txt"), "one\n").unwrap();
    git(&seed, &["add", "a.txt"]);
    git(&seed, &["commit", "-m", "c1"]);
    git(&seed, &["push", "-u", "origin", "main"]);
    for i in 0..n {
        git(&repos, &["clone", origin.to_str().unwrap(), &format!("r{i:02}")]);
    }
    std::fs::write(seed.join("a.txt"), "two\n").unwrap();
    git(&seed, &["commit", "-am", "c2"]);
    git(&seed, &["push", "origin", "main"]);
    for i in 0..n {
        git(&repos.join(format!("r{i:02}")), &["fetch"]);
    }
    repos
}

fn config() -> Config {
    Config {
        extra_env: hermetic_env(),
        probe_timeout: Duration::from_secs(20),
        policy: Policy { max_snapshot_age: Duration::from_secs(86_400), ..Default::default() },
        ..Default::default()
    }
}

async fn run(h: &EngineHandle, plan: Plan) -> git_scylla_core::BatchId {
    let mut events = h.subscribe();
    let batch = h.start_batch(plan, JobOrigin::User).await.unwrap();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == batch) {}
    batch
}

async fn pull_all(h: &EngineHandle) -> git_scylla_core::BatchId {
    let plan = h.plan(Action::Pull { mode: PullMode::FfOnly }, Selection::All).await.unwrap();
    assert!(!plan.eligible.is_empty(), "the fixture gave the pull nothing to do");
    run(h, plan).await
}

async fn settle(h: &EngineHandle) {
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = h.snapshot().await;
}

/// A real probe that, once told to, holds one repository's probes until the
/// test lets them go: a `git status` that has not come back.
struct Held {
    inner: GitCliProbe,
    repo: Mutex<Option<RepoId>>,
    entered: mpsc::UnboundedSender<()>,
    release: Arc<Semaphore>,
}

impl Held {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<()>) {
        let (entered, entered_rx) = mpsc::unbounded_channel();
        let probe = Self {
            inner: GitCliProbe::hermetic(),
            repo: Mutex::new(None),
            entered,
            release: Arc::new(Semaphore::new(0)),
        };
        (Arc::new(probe), entered_rx)
    }

    fn hold(&self, repo: &RepoId) {
        *self.repo.lock().unwrap() = Some(repo.clone());
    }

    /// Let every held probe finish, and stop holding new ones.
    fn release(&self) {
        *self.repo.lock().unwrap() = None;
        self.release.close();
    }
}

impl Probe for Held {
    fn probe<'a>(&'a self, req: ProbeRequest) -> BoxFuture<'a, RepoSnapshot> {
        Box::pin(async move {
            if self.repo.lock().unwrap().as_ref() == Some(&req.found.id) {
                let _ = self.entered.send(());
                let _ = self.release.acquire().await;
            }
            self.inner.probe(req).await
        })
    }

    fn refs<'a>(
        &'a self,
        repos: Vec<RefRequest>,
        query: RefQuery,
    ) -> BoxFuture<'a, Vec<Result<RefAnswer, RefError>>> {
        self.inner.refs(repos, query)
    }
}

/// A real probe that, once told to, takes `delay` longer than `git status`
/// does: a repository large enough that reading it is slow, but not too slow.
struct Slow {
    inner: GitCliProbe,
    delay: Mutex<Duration>,
}

impl Probe for Slow {
    fn probe<'a>(&'a self, req: ProbeRequest) -> BoxFuture<'a, RepoSnapshot> {
        Box::pin(async move {
            let delay = *self.delay.lock().unwrap();
            tokio::time::sleep(delay).await;
            self.inner.probe(req).await
        })
    }

    fn refs<'a>(
        &'a self,
        repos: Vec<RefRequest>,
        query: RefQuery,
    ) -> BoxFuture<'a, Vec<Result<RefAnswer, RefError>>> {
        self.inner.refs(repos, query)
    }
}

fn reasons(plan: &Plan) -> Vec<String> {
    plan.skipped.iter().map(|(_, why)| why.to_string()).collect()
}

// ---- the repair --------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn undoing_a_checkout_is_refused_when_the_branch_it_would_return_to_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 1);
    let repo = repos.join("r00");
    git(&repo, &["checkout", "-b", "feature"]);

    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![repos.clone()], false).await.unwrap();

    let plan = h
        .plan(Action::Checkout { rev: "main".into(), create: false }, Selection::All)
        .await
        .unwrap();
    assert_eq!(plan.eligible.len(), 1, "{:?}", reasons(&plan));
    let batch = run(&h, plan).await;
    settle(&h).await;
    assert_eq!(git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");

    let undoable = h.plan_undo(batch).await.unwrap();
    assert_eq!(undoable.eligible.len(), 1, "{:?}", reasons(&undoable));
    assert!(
        matches!(&undoable.eligible[0].1, Action::Checkout { rev, create: false } if rev == "feature"),
        "{:?}",
        undoable.eligible[0].1
    );

    git(&repo, &["branch", "-D", "feature"]);
    settle(&h).await;
    let gone = h.plan_undo(batch).await.unwrap();
    assert!(gone.eligible.is_empty(), "{:?}", gone.eligible);
    assert_eq!(
        gone.skipped.iter().map(|(_, w)| w.clone()).collect::<Vec<_>>(),
        vec![SkipReason::RefNotFound("feature".into())]
    );

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_batch_can_be_undone_and_every_head_returns() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 3);
    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let before: Vec<String> =
        snaps.iter().map(|s| git(s.path.as_path(), &["rev-parse", "HEAD"])).collect();

    let batch = pull_all(&h).await;
    settle(&h).await;
    let after: Vec<String> =
        snaps.iter().map(|s| git(s.path.as_path(), &["rev-parse", "HEAD"])).collect();
    assert_ne!(before, after, "the pull did not move anything, so there is nothing to undo");

    let plan = h.plan_undo(batch).await.unwrap();
    assert_eq!(plan.eligible.len(), 3, "{:?}", reasons(&plan));
    for (_, action) in &plan.eligible {
        assert!(matches!(action, Action::Reset { mode: ResetMode::Hard, .. }), "{action:?}");
    }

    let undo = h.start_undo(batch, plan).await.unwrap();
    let mut events = h.subscribe();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == undo) {}

    let restored: Vec<String> =
        snaps.iter().map(|s| git(s.path.as_path(), &["rev-parse", "HEAD"])).collect();
    assert_eq!(restored, before, "HEAD did not return to where the batch started");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn undo_is_an_ordinary_plan_with_an_ordinary_confirmation() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 2);
    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![repos.clone()], false).await.unwrap();
    let batch = pull_all(&h).await;
    settle(&h).await;

    let view = h.plan_undo(batch).await.unwrap().view();
    assert!(view.confirm_label.is_some(), "an undo with work to do must offer a control");
    let headline = view.headline.to_lowercase();
    assert!(headline.contains("undo"), "{}", view.headline);
    assert!(
        headline.contains("discards uncommitted work"),
        "the headline does not say what --hard does: {}",
        view.headline
    );
    assert_eq!(view.eligible.as_ref().unwrap().repos.len(), 2);
    engine.shutdown().await;
}

// ---- the guards --------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_that_went_dirty_after_the_batch_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 2);
    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let batch = pull_all(&h).await;
    settle(&h).await;

    std::fs::write(snaps[0].path.join("mine.txt"), "work\n").unwrap();
    h.refresh_repo(snaps[0].id.clone()).await.unwrap();
    settle(&h).await;

    let plan = h.plan_undo(batch).await.unwrap();
    assert_eq!(plan.eligible.len(), 1, "{:?}", reasons(&plan));
    assert!(
        plan.skipped
            .iter()
            .any(|(id, why)| *id == snaps[0].id && *why == SkipReason::DirtyWorktree),
        "{:?}",
        reasons(&plan)
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_committed_on_top_of_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 2);
    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let batch = pull_all(&h).await;
    settle(&h).await;

    let repo = snaps[0].path.clone();
    std::fs::write(repo.join("later.txt"), "after\n").unwrap();
    git(&repo, &["add", "later.txt"]);
    git(&repo, &["commit", "-m", "committed after the batch"]);
    h.refresh_repo(snaps[0].id.clone()).await.unwrap();
    settle(&h).await;

    let plan = h.plan_undo(batch).await.unwrap();
    assert!(
        plan.skipped.iter().any(|(id, why)| *id == snaps[0].id && *why == SkipReason::HeadMoved),
        "{:?}",
        reasons(&plan)
    );
    assert_eq!(plan.eligible.len(), 1);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_head_moved_since_the_last_probe_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 1);
    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let batch = pull_all(&h).await;
    settle(&h).await;

    // Moved outside the tool, and nothing has told the engine: no watcher,
    // no refresh. The last probe it has is from before the commit.
    git(&snaps[0].path, &["commit", "--allow-empty", "-m", "committed behind its back"]);

    let plan = h.plan_undo(batch).await.unwrap();
    assert!(plan.eligible.is_empty(), "{:?}", plan.eligible);
    assert_eq!(plan.skipped, vec![(snaps[0].id.clone(), SkipReason::HeadMoved)]);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_whose_reprobe_does_not_come_back_is_skipped_as_stale() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 2);
    let (probe, mut entered) = Held::new();
    let timeout = Duration::from_secs(3);
    let engine = Engine::with_probe(Config { probe_timeout: timeout, ..config() }, probe.clone());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let batch = pull_all(&h).await;
    settle(&h).await;

    probe.hold(&snaps[0].id);
    let plan = tokio::time::timeout(timeout * 5, h.plan_undo(batch))
        .await
        .expect("the plan waited on a probe that never came back")
        .unwrap();
    assert!(entered.try_recv().is_ok(), "the held repository was never probed again");
    assert_eq!(plan.skipped, vec![(snaps[0].id.clone(), SkipReason::SnapshotStale)]);
    assert_eq!(
        plan.eligible.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        vec![snaps[1].id.clone()]
    );

    probe.release();
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reprobes_that_queue_for_a_probe_slot_are_each_given_their_own_timeout() {
    // One probe at a time, and each takes two thirds of the probe timeout:
    // every one finishes well within its own, but the four together take
    // more than twice as long as any one is allowed.
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 4);
    let probe =
        Arc::new(Slow { inner: GitCliProbe::hermetic(), delay: Mutex::new(Duration::ZERO) });
    let timeout = Duration::from_secs(3);
    let config = Config {
        probe_timeout: timeout,
        limits: Limits { local: 1, ..Limits::default() },
        ..config()
    };
    let engine = Engine::with_probe(config, probe.clone());
    let h = engine.handle();
    h.scan_to_completion(vec![repos.clone()], false).await.unwrap();
    let batch = pull_all(&h).await;
    settle(&h).await;

    *probe.delay.lock().unwrap() = Duration::from_secs(2);
    let plan = h.plan_undo(batch).await.unwrap();
    assert!(plan.skipped.is_empty(), "{:?}", reasons(&plan));
    assert_eq!(plan.eligible.len(), 4);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reprobe_that_overruns_its_own_timeout_is_skipped_as_stale() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 1);
    let probe =
        Arc::new(Slow { inner: GitCliProbe::hermetic(), delay: Mutex::new(Duration::ZERO) });
    let timeout = Duration::from_secs(1);
    let engine = Engine::with_probe(Config { probe_timeout: timeout, ..config() }, probe.clone());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let batch = pull_all(&h).await;
    settle(&h).await;

    // Half as long again as it is allowed: what it read, it read too late.
    *probe.delay.lock().unwrap() = timeout * 3 / 2;
    let plan = h.plan_undo(batch).await.unwrap();
    assert!(plan.eligible.is_empty(), "{:?}", plan.eligible);
    assert_eq!(plan.skipped, vec![(snaps[0].id.clone(), SkipReason::SnapshotStale)]);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_engine_keeps_serving_while_an_undo_waits_for_its_reprobes() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 1);
    let (probe, mut entered) = Held::new();
    let engine = Engine::with_probe(config(), probe.clone());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let batch = pull_all(&h).await;
    settle(&h).await;

    probe.hold(&snaps[0].id);
    let planning = tokio::spawn({
        let h = h.clone();
        async move { h.plan_undo(batch).await.unwrap() }
    });
    entered.recv().await.expect("the repository was never probed again");

    let answered = tokio::time::timeout(Duration::from_secs(2), h.snapshot()).await;
    assert!(answered.is_ok(), "the engine stopped answering while the undo waited");
    assert!(!planning.is_finished(), "the undo was planned without waiting for its re-probe");

    // Nothing moved the repository, so the fresh snapshot still allows it.
    probe.release();
    let plan = planning.await.unwrap();
    assert_eq!(plan.eligible.len(), 1, "{:?}", reasons(&plan));
    assert!(plan.skipped.is_empty(), "{:?}", reasons(&plan));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_left_mid_operation_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 2);
    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let batch = pull_all(&h).await;
    settle(&h).await;

    let repo = snaps[0].path.clone();
    std::fs::write(repo.join(".git/MERGE_HEAD"), git(&repo, &["rev-parse", "HEAD"])).unwrap();
    h.refresh_repo(snaps[0].id.clone()).await.unwrap();
    settle(&h).await;

    let plan = h.plan_undo(batch).await.unwrap();
    assert!(
        plan.skipped.iter().any(
            |(id, why)| *id == snaps[0].id && matches!(why, SkipReason::OperationInProgress(_))
        ),
        "{:?}",
        reasons(&plan)
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_batch_offers_nothing_to_undo() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 2);
    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![repos.clone()], false).await.unwrap();

    let plan = h.plan(Action::Fetch { prune: false, tags: false }, Selection::All).await.unwrap();
    let batch = run(&h, plan).await;
    settle(&h).await;

    let plan = h.plan_undo(batch).await.unwrap();
    assert!(plan.is_empty());
    assert!(
        reasons(&plan).iter().all(|r| r.contains("remote-tracking refs")),
        "{:?}",
        reasons(&plan)
    );
    assert_eq!(plan.action, None, "nothing to undo, yet the plan names an action");
    let view = plan.view();
    assert!(view.confirm_label.is_none());
    assert!(!view.headline.to_lowercase().contains("reset"), "{}", view.headline);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_undo_is_never_itself_undone() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 2);
    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![repos.clone()], false).await.unwrap();
    let batch = pull_all(&h).await;
    settle(&h).await;

    let plan = h.plan_undo(batch).await.unwrap();
    let undo = h.start_undo(batch, plan).await.unwrap();
    let mut events = h.subscribe();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == undo) {}
    settle(&h).await;

    let second = h.plan_undo(undo).await.unwrap();
    assert!(second.is_empty(), "an undo offered an undo of itself");
    assert_eq!(second.considered, 0);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_the_engine_never_had_plans_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 1);
    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![repos], false).await.unwrap();

    let plan = h.plan_undo(git_scylla_core::BatchId(999)).await.unwrap();
    assert!(plan.is_empty());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_failed_has_nothing_to_repair() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = world(tmp.path(), 1);
    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;

    let action = Action::Checkout { rev: "no-such-branch".into(), create: false };
    let plan = Plan {
        action: Some(action.clone()),
        eligible: vec![(snaps[0].id.clone(), action)],
        skipped: vec![],
        considered: 1,
        warning: None,
    };
    let batch = run(&h, plan).await;
    assert!(h.jobs(batch).await.unwrap().iter().all(|j| j.state != JobState::Ok));
    settle(&h).await;

    let plan = h.plan_undo(batch).await.unwrap();
    assert!(plan.is_empty());
    assert!(reasons(&plan).iter().any(|r| r.contains("did not run")), "{:?}", reasons(&plan));
    engine.shutdown().await;
}
