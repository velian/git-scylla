//! The startup cache.
#![allow(
    clippy::await_holding_lock,
    reason = "the lock serializes a process-wide environment variable for the \
              whole of each test, which is exactly as long as it must be held"
)]

use git_scylla_core::{Action, ProbeOutcome, RepoId, RepoSnapshot, SkipReason};
use git_scylla_discovery::DiscoveryError;
use git_scylla_engine::{Config, Engine, Event, Policy, Selection};
use git_scylla_probe::{
    BoxFuture, GitCliProbe, Probe, ProbeRequest, RefAnswer, RefError, RefQuery, RefRequest,
};
use git_scylla_testkit::{git, hermetic_env};
use git_scylla_watch::Invalidation;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

static STATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A private state directory, held for the duration of one test.
///
/// `$GIT_SCYLLA_STATE_DIR` is process-wide, so the tests in this binary take a
/// lock rather than racing each other's cache file — and the variable is
/// cleared on drop, so a test that panics cannot leak it into the next one.
struct StateDir {
    dir: tempfile::TempDir,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl StateDir {
    fn new() -> Self {
        let lock = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("GIT_SCYLLA_STATE_DIR", dir.path());
        Self { dir, _lock: lock }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        std::env::remove_var("GIT_SCYLLA_STATE_DIR");
    }
}

/// `n` repositories with one commit each.
fn repos(dir: &Path, n: usize) -> PathBuf {
    let repos = dir.join("repos");
    std::fs::create_dir_all(&repos).unwrap();
    let repos = repos.canonicalize().unwrap();
    for i in 0..n {
        let name = format!("r{i:02}");
        git(&repos, &["init", "-b", "main", &name]);
        let p = repos.join(&name);
        std::fs::write(p.join("a.txt"), "a\n").unwrap();
        git(&p, &["add", "a.txt"]);
        git(&p, &["commit", "-m", "c1"]);
    }
    repos
}

fn config() -> Config {
    Config {
        extra_env: hermetic_env(),
        probe_timeout: Duration::from_secs(20),
        policy: Policy { max_snapshot_age: Duration::from_secs(86_400), ..Default::default() },
        cache: git_scylla_engine::CacheMode::ReadWrite,
        ..Default::default()
    }
}

/// Run one engine over `roots` to completion, then stop it — which is what
/// flushes the cache.
async fn one_run(roots: Vec<PathBuf>) -> usize {
    let engine = Engine::start(config());
    let h = engine.handle();
    let n = h.scan_to_completion(roots, false).await.unwrap().snapshots.len();
    engine.shutdown().await;
    n
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_launch_has_rows_before_it_has_a_scan() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let roots = vec![repos(tmp.path(), 3)];

    assert_eq!(one_run(roots.clone()).await, 3, "the first run has to scan for them");

    // The second engine serves the cache when the scan is *asked for*, before
    // the walk has found anything.
    let engine = Engine::start(config());
    let h = engine.handle();
    let mut events = h.subscribe();
    let scan = h.start_scan(roots.clone(), false).await.unwrap();

    let first = loop {
        match events.recv().await.unwrap() {
            git_scylla_engine::Event::ReposUpserted(snaps) => break snaps,
            _ => continue,
        }
    };
    assert_eq!(first.len(), 3, "the cached rows arrive in one batch, not one at a time");
    // ...and every one of them is unusable until the scan replaces it.
    let now = SystemTime::now();
    assert!(
        first.iter().all(|s| s.is_stale(now, Duration::from_secs(30))),
        "a cached row must never present as current"
    );

    let _ = scan;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_the_rescan_does_not_find_is_dropped_when_the_scan_ends() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 3);
    let roots = vec![root.clone()];

    assert_eq!(one_run(roots.clone()).await, 3);

    // One goes away while nothing is running.
    std::fs::remove_dir_all(root.join("r01")).unwrap();

    let engine = Engine::start(config());
    let h = engine.handle();
    let outcome = h.scan_to_completion(roots.clone(), false).await.unwrap();
    // `scan_to_completion` reads the snapshot after `ScanDone`, and the pruning
    // happens before that event is emitted — so the row is already gone.
    assert_eq!(outcome.snapshots.len(), 2, "{:?}", names(&outcome.snapshots));
    assert!(!names(&outcome.snapshots).contains(&"r01".to_string()));
    engine.shutdown().await;
    assert_eq!(cached(&roots), vec![root.join("r00"), root.join("r02")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cache_for_other_roots_is_not_this_window_s() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let a = repos(&tmp.path().join("a"), 2);
    let b = repos(&tmp.path().join("b"), 1);

    assert_eq!(one_run(vec![a]).await, 2);

    // Different roots: the cache is not wrong, but showing it would put rows on
    // screen the user has since removed a root for.
    let engine = Engine::start(config());
    let h = engine.handle();
    let mut events = h.subscribe();
    h.start_scan(vec![b], false).await.unwrap();
    let first = loop {
        match events.recv().await.unwrap() {
            git_scylla_engine::Event::ReposUpserted(snaps) => break snaps,
            _ => continue,
        }
    };
    assert_eq!(first.len(), 1, "the first rows came from the scan, not the cache");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_with_the_cache_off_neither_reads_nor_writes_one() {
    // The CLI's setting. It is a one-shot process whose roots are whatever was
    // on the command line, so it must not clobber the application's cache.
    let state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let roots = vec![repos(tmp.path(), 2)];

    let engine = Engine::start(Config { cache: git_scylla_engine::CacheMode::Off, ..config() });
    let h = engine.handle();
    h.scan_to_completion(roots, false).await.unwrap();
    engine.shutdown().await;

    assert!(!state.path().join("cache.json").exists(), "the CLI wrote a cache");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_cache_costs_a_slower_launch_and_nothing_else() {
    let state = StateDir::new();
    std::fs::write(state.path().join("cache.json"), b"{ half a fi").unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let roots = vec![repos(tmp.path(), 2)];

    // Killing the app mid-write is the case: the file is there and unreadable.
    assert_eq!(one_run(roots).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_cached_is_what_was_probed() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 2);
    std::fs::write(root.join("r00/untracked.txt"), "x\n").unwrap();
    let roots = vec![root];

    one_run(roots.clone()).await;

    let cache = git_scylla_store::Cache::load_for(&roots).expect("a cache");
    assert_eq!(cache.repos.len(), 2);
    let dirty = cache.repos.iter().find(|s| s.id.name() == "r00").unwrap();
    assert_eq!(dirty.work.untracked, 1, "the cache kept the facts, not just the paths");
    assert!(cache.repos.iter().all(|s| s.outcome == ProbeOutcome::Ok));
}

/// A probe that holds one repository's probes until the test lets them go.
struct Held {
    inner: GitCliProbe,
    repo: RepoId,
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Semaphore>,
}

impl Probe for Held {
    fn probe<'a>(&'a self, req: ProbeRequest) -> BoxFuture<'a, RepoSnapshot> {
        Box::pin(async move {
            if req.found.id == self.repo {
                let _ = self.entered.send(());
                self.release.acquire().await.unwrap().forget();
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

#[tokio::test(flavor = "multi_thread")]
async fn a_probe_answer_for_a_removed_repository_does_not_rewrite_the_cache() {
    // The answer is dropped, so there is nothing new to write: the removal
    // already wrote the cache without it.
    let state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 2);
    let roots = vec![root.clone()];
    let doomed = RepoId::from_canonical(root.join("r00"));
    let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(1));
    let probe = Arc::new(Held {
        inner: GitCliProbe::hermetic(),
        repo: doomed.clone(),
        entered: entered_tx,
        release: Arc::clone(&release),
    });
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();
    assert_eq!(h.scan_to_completion(roots.clone(), false).await.unwrap().snapshots.len(), 2);
    entered.recv().await.unwrap();

    // A re-probe in flight when the repository goes.
    h.refresh_repo(doomed.clone()).await.unwrap();
    entered.recv().await.unwrap();
    let mut events = h.subscribe();
    std::fs::remove_dir_all(doomed.path()).unwrap();
    h.invalidate(Invalidation::Gone(vec![doomed.clone()])).await.unwrap();
    while !matches!(events.recv().await.unwrap(), Event::ReposRemoved(_)) {}

    // Wait for the removal to be written, then take the file away: anything
    // that writes it again from here on had something it thought was new.
    let written = tokio::time::timeout(Duration::from_secs(10), async {
        while git_scylla_store::Cache::load_for(&roots).is_none_or(|c| c.repos.len() != 1) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(written.is_ok(), "the removal was never written to the cache");
    std::fs::remove_file(state.path().join("cache.json")).unwrap();

    release.add_permits(1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _ = h.snapshot().await.unwrap();
    // Shutting down writes the cache if, and only if, something marked it.
    engine.shutdown().await;

    assert!(
        !state.path().join("cache.json").exists(),
        "the dropped answer marked the cache as needing a write"
    );
}

/// The repositories the cache file for `roots` holds rows for.
fn cached(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = git_scylla_store::Cache::load_for(roots)
        .map(|c| c.repos.into_iter().map(|s| s.path).collect())
        .unwrap_or_default();
    paths.sort();
    paths
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_scan_leaves_the_cached_rows_it_did_not_confirm() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 3);
    let roots = vec![root.clone()];
    assert_eq!(one_run(roots.clone()).await, 3);

    // Gone from disk, so no scan can confirm it: only one that looked
    // everywhere may conclude it is gone for good.
    std::fs::remove_dir_all(root.join("r01")).unwrap();

    // One repository's probe is held, so the scan cannot settle before the
    // cancel has been taken, however far its walk got.
    let (entered_tx, _entered) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let probe = Arc::new(Held {
        inner: GitCliProbe::hermetic(),
        repo: RepoId::from_canonical(root.join("r00")),
        entered: entered_tx,
        release: Arc::clone(&release),
    });
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();
    let mut events = h.subscribe();
    let scan = h.start_scan(roots.clone(), false).await.unwrap();
    h.cancel_scan(scan).await.unwrap();
    let _ = h.snapshot().await.unwrap();
    release.add_permits(1);
    loop {
        match events.recv().await.unwrap() {
            Event::ScanDone { scan: done, .. } if done == scan => break,
            Event::ReposRemoved(ids) => panic!("a cancelled scan removed {ids:?}"),
            _ => continue,
        }
    }

    let snaps = h.snapshot().await.unwrap();
    let r01 = snaps.iter().find(|s| s.id.name() == "r01").expect("the cached row was removed");
    assert!(r01.from_cache, "a row nothing confirmed must still say it came from the cache");
    engine.shutdown().await;

    assert!(cached(&roots).contains(&root.join("r01")), "the cache was rewritten without it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_root_that_is_not_there_keeps_its_cached_rows() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let drive = repos(&tmp.path().join("drive"), 1);
    let home = repos(&tmp.path().join("home"), 2);
    let roots = vec![drive.clone(), home.clone()];
    assert_eq!(one_run(roots.clone()).await, 3);

    // The drive is unplugged, and a repository on the root that is there is
    // deleted: the scan looked for the second and could not look for the first.
    let unplugged = tmp.path().join("unplugged");
    std::fs::rename(tmp.path().join("drive"), &unplugged).unwrap();
    std::fs::remove_dir_all(home.join("r01")).unwrap();

    let engine = Engine::start(config());
    let h = engine.handle();
    let outcome = h.scan_to_completion(roots.clone(), false).await.unwrap();
    assert!(
        outcome.errors.contains(&DiscoveryError::UnusableRoot(drive.clone())),
        "{:?}",
        outcome.errors
    );
    let rows: Vec<(PathBuf, bool)> =
        outcome.snapshots.iter().map(|s| (s.path.clone(), s.from_cache)).collect();
    assert_eq!(
        rows,
        vec![(drive.join("r00"), true), (home.join("r00"), false)],
        "the unplugged drive's row stays, still from the cache; the deleted one goes"
    );

    // Kept is not current: nothing that needs a fresh snapshot may use it.
    let kept = RepoId::from_canonical(drive.join("r00"));
    for action in
        [Action::Fetch { prune: true, tags: false }, Action::Stash { include_untracked: false }]
    {
        let plan = h.plan(action.clone(), Selection::All).await.unwrap();
        assert!(
            plan.skipped.contains(&(kept.clone(), SkipReason::SnapshotStale)),
            "{action:?} was offered a row from the cache: {plan:?}"
        );
        assert!(plan.eligible.iter().all(|(id, _)| *id != kept), "{action:?}: {plan:?}");
    }
    engine.shutdown().await;

    assert_eq!(cached(&roots), vec![drive.join("r00"), home.join("r00")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_directory_the_walk_cannot_read_keeps_the_cached_rows_inside_it() {
    use std::os::unix::fs::PermissionsExt;
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 3);
    let roots = vec![root.clone()];
    assert_eq!(one_run(roots.clone()).await, 3);

    // Access taken away (macOS privacy settings do this per directory), and a
    // repository elsewhere in the same root deleted.
    let locked = root.join("r01");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::remove_dir_all(root.join("r02")).unwrap();

    let engine = Engine::start(config());
    let h = engine.handle();
    let outcome = h.scan_to_completion(roots.clone(), false).await.unwrap();
    engine.shutdown().await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        outcome
            .errors
            .iter()
            .any(|e| matches!(e, DiscoveryError::Unreadable { path, .. } if *path == locked)),
        "{:?}",
        outcome.errors
    );
    let rows: Vec<(PathBuf, bool)> =
        outcome.snapshots.iter().map(|s| (s.path.clone(), s.from_cache)).collect();
    assert_eq!(rows, vec![(root.join("r00"), false), (locked.clone(), true)]);
    assert_eq!(cached(&roots), vec![root.join("r00"), locked]);
}

/// `n` empty directories under `dir/pile`, for a walk that takes a while to
/// get through them.
fn pile(dir: &Path, n: usize) {
    for i in 0..n / 100 {
        for j in 0..100 {
            std::fs::create_dir_all(dir.join("pile").join(format!("d{i}")).join(format!("e{j}")))
                .unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn quitting_during_a_scan_stops_it_and_keeps_the_cached_rows() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 2);
    let roots = vec![root.clone()];
    assert_eq!(one_run(roots.clone()).await, 2);

    // A walk that takes a while (about a second here), and a cached row only
    // a walk that went everywhere could conclude is gone.
    pile(&root, 40_000);
    std::fs::remove_dir_all(root.join("r01")).unwrap();

    let engine = Engine::start(config());
    let h = engine.handle();
    let started = std::time::Instant::now();
    h.start_scan(roots.clone(), false).await.unwrap();
    engine.cancel_and_shutdown().await;
    let took = started.elapsed();

    assert!(took < Duration::from_millis(250), "quitting waited {took:?} for the walk");
    assert!(
        cached(&roots).contains(&root.join("r01")),
        "quitting let the scan finish its walk and remove the cached row"
    );
}

fn names(snaps: &[git_scylla_core::RepoSnapshot]) -> Vec<String> {
    snaps.iter().map(|s| s.id.name().to_string()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cache_is_not_written_while_nothing_has_changed() {
    let state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let roots = vec![repos(tmp.path(), 2)];

    let engine = Engine::start(config());
    let h = engine.handle();
    assert_eq!(h.scan_to_completion(roots.clone(), false).await.unwrap().snapshots.len(), 2);
    let written = tokio::time::timeout(Duration::from_secs(10), async {
        while git_scylla_store::Cache::load_for(&roots).is_none_or(|c| c.repos.len() != 2) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(written.is_ok(), "the scan was never written to the cache");

    // Anything that writes the file again from here on thought something
    // had changed. Longer than the write-back delay, then a stop, which
    // writes if and only if something is owed.
    std::fs::remove_file(state.path().join("cache.json")).unwrap();
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert!(!state.path().join("cache.json").exists(), "an idle engine rewrote the cache");
    engine.shutdown().await;
    assert!(!state.path().join("cache.json").exists(), "stopping rewrote an unchanged cache");
}
