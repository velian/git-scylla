//! The watcher against the engine.
//!
//! `crates/watch` unit-tests its own rules — which repository a path belongs
//! to, which paths matter, what a debounce window collapses to. What can only
//! be asserted here is the half the engine owns: that an invalidation is a
//! *request*, and that the busy marker refuses it.

use git_scylla_core::{Action, JobOrigin, JobState, RepoId, RepoSnapshot};
use git_scylla_engine::{Config, Engine, EngineHandle, Event, Plan, Policy, Selection};
use git_scylla_probe::{
    BoxFuture, GitCliProbe, Probe, ProbeRequest, RefAnswer, RefError, RefQuery, RefRequest,
};
use git_scylla_testkit::{git, hermetic_env};
use git_scylla_watch::{Change, Index, Invalidation, Observed, Pending, Watched};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---- fixtures ----------------------------------------------------------

/// A bare origin with one commit, and `n` clones of it.
fn clones(dir: &Path, n: usize) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let repos = dir.join("repos");
    let scratch = dir.join("scratch");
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
    // Move origin forward and let each clone learn about it, so a pull has
    // work: `behind` is computed from the local tracking ref, which only
    // advances on fetch.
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

type Counts = Arc<Mutex<std::collections::HashMap<RepoId, usize>>>;

/// A probe that counts what it was asked to do.
struct Counting {
    inner: GitCliProbe,
    per_repo: Counts,
    total: Arc<AtomicUsize>,
}

impl Probe for Counting {
    fn probe<'a>(&'a self, req: ProbeRequest) -> BoxFuture<'a, RepoSnapshot> {
        *self.per_repo.lock().unwrap().entry(req.found.id.clone()).or_default() += 1;
        self.total.fetch_add(1, Ordering::SeqCst);
        self.inner.probe(req)
    }

    /// Uncounted, and forwarded: these tests are about how often a repository
    /// is *probed*, and folding ref reads into that count would change what the
    /// assertions mean.
    fn refs<'a>(
        &'a self,
        repos: Vec<RefRequest>,
        query: RefQuery,
    ) -> BoxFuture<'a, Vec<Result<RefAnswer, RefError>>> {
        self.inner.refs(repos, query)
    }
}

fn counting() -> (Arc<Counting>, Counts, Arc<AtomicUsize>) {
    let per_repo: Counts = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let total = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(Counting {
        inner: GitCliProbe::hermetic(),
        per_repo: Arc::clone(&per_repo),
        total: Arc::clone(&total),
    });
    (probe, per_repo, total)
}

/// A probe that holds one repository's probes until the test lets them go, so
/// a probe can be put in flight and kept there while something else happens.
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

/// A [`Held`] probe for `repo`, the receiver that hears each probe of it
/// start, and the semaphore whose permits let one finish apiece.
fn held(
    repo: RepoId,
) -> (Arc<Held>, tokio::sync::mpsc::UnboundedReceiver<()>, Arc<tokio::sync::Semaphore>) {
    let (entered, entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let probe = Arc::new(Held {
        inner: GitCliProbe::hermetic(),
        repo,
        entered,
        release: Arc::clone(&release),
    });
    (probe, entered_rx, release)
}

async fn settle(h: &EngineHandle) {
    // The engine is asynchronous by design: an invalidation and the probe it
    // causes are two events, in that order.
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = h.snapshot().await;
}

// ---- collapsing an event storm ------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_storm_of_events_during_a_job_collapses_to_one_reprobe() {
    // "A fetch writing thousands of objects produces exactly one re-probe" has
    // two halves, and this is the engine's. `crates/watch` discards the object
    // writes outright; what reaches here is whatever survives, and the busy
    // marker has to collapse it however much there is.
    //
    // The job is a stall rather than a real pull, deliberately: a local pull
    // finishes in milliseconds, so events sent "during" it would race the end
    // of it and a straggler arriving afterwards would earn a third probe
    // legitimately. That would make the test flaky about a property that is not
    // the one under test.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 3);
    let (probe, per_repo, total) = counting();
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();

    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    assert_eq!(snaps.len(), 3);
    assert_eq!(total.load(Ordering::SeqCst), 3, "one probe each during the scan");

    let stall = Action::Custom {
        args: vec!["-c".into(), "alias.stall=!sh -c 'sleep 2'".into(), "stall".into()],
        network: true,
        mutating: true,
    };
    let plan = Plan {
        action: Some(stall.clone()),
        eligible: snaps.iter().map(|s| (s.id.clone(), stall.clone())).collect(),
        skipped: vec![],
        considered: snaps.len(),
        warning: None,
    };

    let mut events = h.subscribe();
    let batch = h.start_batch(plan, JobOrigin::User).await.unwrap();
    let mut running = 0;
    while running < 3 {
        if let Ok(Event::JobStateChanged { state: JobState::Running, .. }) = events.recv().await {
            running += 1;
        }
    }

    // Every repository holds a job now. Report a storm at each.
    for snap in &snaps {
        for _ in 0..50 {
            h.invalidate(Invalidation::Repos(vec![snap.id.clone()])).await.unwrap();
        }
    }

    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == batch) {}
    settle(&h).await;
    engine.shutdown().await;

    let counts = per_repo.lock().unwrap();
    for snap in &snaps {
        let n = counts[&snap.id];
        // One for the scan, then exactly one more — however many of the 50
        // arrived while the job held the repository.
        assert_eq!(n, 2, "{} was probed {n} times, not twice", snap.id.name());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalidation_re_probes_a_repository_that_is_not_busy() {
    // The other half: with nothing in flight, a report is acted on rather than
    // deferred. Editing a file has to move the row.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 1);
    let (probe, per_repo, _) = counting();
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();

    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let id = snaps[0].id.clone();
    assert!(snaps[0].is_clean());

    std::fs::write(id.path().join("untracked.txt"), "hello\n").unwrap();
    h.invalidate(Invalidation::Repos(vec![id.clone()])).await.unwrap();
    settle(&h).await;

    let after = h.snapshot().await.unwrap();
    assert_eq!(after[0].work.untracked, 1, "the row did not catch up");
    assert_eq!(per_repo.lock().unwrap()[&id], 2);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_appearing_is_discovered_without_a_rescan() {
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 1);
    let engine = Engine::start(config());
    let h = engine.handle();
    assert_eq!(h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots.len(), 1);

    // Clone a second one, the way a user would, and report only the `.git`.
    let origin = tmp.path().canonicalize().unwrap().join("origin.git");
    git(&repos, &["clone", origin.to_str().unwrap(), "fresh"]);
    h.invalidate(Invalidation::Discover(repos.join("fresh"))).await.unwrap();
    settle(&h).await;

    let after = h.snapshot().await.unwrap();
    assert_eq!(after.len(), 2, "{:?}", after.iter().map(|s| s.id.name()).collect::<Vec<_>>());
    assert!(after.iter().any(|s| s.id.name() == "fresh"));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_that_went_away_leaves_the_grid() {
    // A row for a directory the user deleted is worse than no row: every action
    // offered on it will fail.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 2);
    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    assert_eq!(snaps.len(), 2);
    let doomed = snaps[0].id.clone();

    let mut events = h.subscribe();
    std::fs::remove_dir_all(doomed.path()).unwrap();
    h.invalidate(Invalidation::Gone(vec![doomed.clone()])).await.unwrap();

    let removed = loop {
        match events.recv().await.unwrap() {
            Event::ReposRemoved(ids) => break ids,
            _ => continue,
        }
    };
    assert_eq!(removed, vec![doomed.clone()]);

    let after = h.snapshot().await.unwrap();
    assert_eq!(after.len(), 1);
    assert!(!after.iter().any(|s| s.id == doomed));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_probe_in_flight_when_a_repository_goes_does_not_bring_it_back() {
    // Deleting a repository's directory deletes its worktree first, and the
    // watcher reports those deletions as a change to re-probe before the git
    // directory goes and it can report the repository gone. The probe that
    // started is still running when the removal lands. Its answer is about a
    // repository the engine no longer holds, and a row put back from it is one
    // every action would fail on.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 2);
    let doomed = RepoId::from_canonical(repos.join("r00"));
    let (probe, mut entered, release) = held(doomed.clone());
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();

    // The scan's own probe of it is let through.
    release.add_permits(1);
    assert_eq!(h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots.len(), 2);
    entered.recv().await.unwrap();

    h.refresh_repo(doomed.clone()).await.unwrap();
    entered.recv().await.unwrap();

    let mut events = h.subscribe();
    std::fs::remove_dir_all(doomed.path()).unwrap();
    h.invalidate(Invalidation::Gone(vec![doomed.clone()])).await.unwrap();
    loop {
        if let Event::ReposRemoved(ids) = events.recv().await.unwrap() {
            assert_eq!(ids, vec![doomed.clone()]);
            break;
        }
    }

    release.add_permits(1);
    settle(&h).await;

    let after = h.snapshot().await.unwrap();
    assert!(!after.iter().any(|s| s.id == doomed), "the removed repository came back");
    assert_eq!(after.len(), 1);
    while let Ok(event) = events.try_recv() {
        if let Event::ReposUpserted(snaps) = event {
            assert!(
                !snaps.iter().any(|s| s.id == doomed),
                "a row was announced for a repository after its removal"
            );
        }
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scan_waiting_on_a_repository_that_goes_still_finishes() {
    // The probe's answer is dropped, but a scan was counting on it. Dropping
    // the scan's wait along with it would leave the scan running for ever.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 2);
    let doomed = RepoId::from_canonical(repos.join("r00"));
    let (probe, mut entered, release) = held(doomed.clone());
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();

    let mut events = h.subscribe();
    let scan = h.start_scan(vec![repos.clone()], false).await.unwrap();
    entered.recv().await.unwrap();

    // Everything else has answered, so the held probe is the scan's last.
    let (mut removed, mut others) = (false, false);
    std::fs::remove_dir_all(doomed.path()).unwrap();
    h.invalidate(Invalidation::Gone(vec![doomed.clone()])).await.unwrap();
    while !(removed && others) {
        match events.recv().await.unwrap() {
            Event::ReposRemoved(_) => removed = true,
            Event::ReposUpserted(snaps) if snaps.iter().any(|s| s.id != doomed) => others = true,
            _ => {}
        }
    }
    release.add_permits(1);

    let done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::ScanDone { scan: id, .. } = events.recv().await.unwrap() {
                if id == scan {
                    break;
                }
            }
        }
    })
    .await;
    assert!(done.is_ok(), "the scan never finished");

    let after = h.snapshot().await.unwrap();
    assert_eq!(after.iter().map(|s| s.id.name()).collect::<Vec<_>>(), vec!["r01"]);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalidation_for_a_repository_the_engine_never_had_is_ignored() {
    // The watcher's index is rebuilt after the working set changes, so it can
    // briefly name a repository this actor has already dropped. That must not panic and
    // must not resurrect a row.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 1);
    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![repos.clone()], false).await.unwrap();

    let ghost = RepoId::from_canonical(repos.join("never-existed"));
    h.invalidate(Invalidation::Repos(vec![ghost.clone()])).await.unwrap();
    h.invalidate(Invalidation::Gone(vec![ghost])).await.unwrap();
    settle(&h).await;

    assert_eq!(h.snapshot().await.unwrap().len(), 1);
    engine.shutdown().await;
}

// ---- the watcher's own pipeline, end to end ----------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_pipeline_turns_real_paths_into_the_right_requests() {
    // `Pending` against an index built the way the engine builds it, over the
    // paths a real `git pull` touches. The pieces are unit-tested apart; this
    // is the seam.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 1);
    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![repos.clone()], false).await.unwrap();

    let watched: Vec<Watched> = h.watched().await.unwrap();
    assert_eq!(watched.len(), 1);
    let repo = watched[0].path.clone();
    let index = Index::new(watched);

    let mut pending = Pending::default();
    let touched = |p: PathBuf| Observed::new(p, Change::Touched);
    for i in 0..500 {
        pending.absorb(&index, &touched(repo.join(format!(".git/objects/ab/{i:03}"))), &|p| {
            p.exists()
        });
    }
    assert!(pending.is_empty(), "a fetch's objects are not news");

    pending.absorb(&index, &touched(repo.join(".git/refs/remotes/origin/main")), &|p| p.exists());
    pending.absorb(&index, &touched(repo.join("a.txt")), &|p| p.exists());
    assert_eq!(
        pending.drain(),
        [Invalidation::Repos(vec![RepoId::from_canonical(&repo)])],
        "one repository, one request"
    );

    engine.shutdown().await;
}

// ---- engine integration -------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_directory_cannot_spin_the_probe_pool() {
    // The watcher's debounce collapses one window; a directory being written to
    // *continuously* produces a fresh window every 300 ms forever, and each one
    // would otherwise be a `git status`.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 1);
    let (probe, per_repo, _) = counting();
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let id = snaps[0].id.clone();

    // Two seconds of a build directory, reported the way a watcher would.
    let until = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < until {
        h.invalidate(Invalidation::Repos(vec![id.clone()])).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    settle(&h).await;
    engine.shutdown().await;

    // **What this test is for is the plumbing**, not the arithmetic: that a
    // hundred real watcher reports reach the engine, and that the rate limit is
    // wired to them at all.
    //
    // The limit itself is stated exactly, without a clock, in
    // `probe_traffic::tests::an_observed_request_waits_for_the_interval_and_is_
    // not_dropped`. Asserting a number here could only ever be approximate —
    // the count depends on how the sleeps landed — so the bound left is the
    // loose one that catches the two real failures: nothing got through, or
    // everything did.
    let n = per_repo.lock().unwrap()[&id];
    assert!(n >= 2, "the noise was ignored entirely");
    assert!(n <= 5, "{n} probes for two seconds of noise — the limit is not wired up");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_finishing_is_never_rate_limited() {
    // The limit must not delay the row that shows a job's result. A completed
    // job is a definite change and there is exactly one of it.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 2);
    let (probe, per_repo, _) = counting();
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;

    // Immediately — well inside the rate limit's window from the scan's probe.
    let plan = h.plan(Action::Fetch { prune: false, tags: false }, Selection::All).await.unwrap();
    let mut events = h.subscribe();
    let batch = h.start_batch(plan, JobOrigin::User).await.unwrap();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == batch) {}

    // A short wait, much less than the rate limit: the re-probe must already
    // have happened.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let counts = per_repo.lock().unwrap().clone();
    for snap in &snaps {
        assert_eq!(counts[&snap.id], 2, "{} was not re-probed promptly", snap.id.name());
    }
    drop(counts);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn watcher_coverage_is_what_keeps_a_quiet_repository_current() {
    // A snapshot goes stale by *sitting still*. Without coverage a repository
    // nobody touches is refused every action thirty seconds after launch, with
    // "refresh first", while being perfectly current. A watcher is a positive
    // guarantee that nothing changed, which is better evidence than a
    // timestamp.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 1);
    let engine = Engine::start(Config {
        policy: git_scylla_engine::Policy {
            max_snapshot_age: Duration::from_millis(1),
            ..Default::default()
        },
        ..config()
    });
    let h = engine.handle();
    h.scan_to_completion(vec![repos.clone()], false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Uncovered: the bound has passed, so the row is stale and a pull is
    // refused by name rather than acted on.
    let plan = h
        .plan(Action::Pull { mode: git_scylla_core::PullMode::FfOnly }, Selection::All)
        .await
        .unwrap();
    assert!(plan.is_empty());
    assert!(
        plan.skipped.iter().all(|(_, why)| *why == git_scylla_core::SkipReason::SnapshotStale),
        "{:?}",
        plan.skipped
    );

    // Covered: the same row, the same age, and now current.
    let covered = h.snapshot().await.unwrap().into_iter().map(|s| s.id).collect();
    h.set_watched(covered).await.unwrap();
    settle(&h).await;
    let plan = h
        .plan(Action::Pull { mode: git_scylla_core::PullMode::FfOnly }, Selection::All)
        .await
        .unwrap();
    assert_eq!(plan.eligible.len(), 1, "{:?}", plan.skipped);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn coverage_is_per_repository_and_a_newcomer_is_not_covered() {
    // A repository discovered after the watcher's index was filled is one the
    // watcher cannot attribute a change to. Trusting its snapshot as current
    // would judge plans on a row nobody is keeping current.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 1);
    let engine = Engine::start(Config {
        policy: git_scylla_engine::Policy {
            max_snapshot_age: Duration::from_millis(1),
            ..Default::default()
        },
        ..config()
    });
    let h = engine.handle();
    let scanned = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    h.set_watched(vec![scanned[0].id.clone()]).await.unwrap();

    let origin = tmp.path().canonicalize().unwrap().join("origin.git");
    git(&repos, &["clone", origin.to_str().unwrap(), "fresh"]);
    h.invalidate(Invalidation::Discover(repos.join("fresh"))).await.unwrap();
    settle(&h).await;

    let after = h.snapshot().await.unwrap();
    let fresh = after.iter().find(|s| s.id.name() == "fresh").expect("fresh was discovered");
    assert!(!fresh.watched, "nothing has told the engine the watcher covers it");

    let plan = h
        .plan(Action::Pull { mode: git_scylla_core::PullMode::FfOnly }, Selection::All)
        .await
        .unwrap();
    assert_eq!(
        plan.eligible.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        vec![scanned[0].id.clone()],
        "{:?}",
        plan.skipped
    );
    assert_eq!(plan.skipped, vec![(fresh.id.clone(), git_scylla_core::SkipReason::SnapshotStale)]);

    // Covered once it is: the same list the index holds.
    h.set_watched(after.iter().map(|s| s.id.clone()).collect()).await.unwrap();
    assert!(h.snapshot().await.unwrap().iter().all(|s| s.watched));
    engine.shutdown().await;
}

// ---- the backend losing history -----------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_rescan_re_probes_every_known_repository_exactly_once() {
    // The backend cannot say what changed, so every repository the engine
    // holds is owed a probe: one, not one per anything.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 3);
    let (probe, per_repo, total) = counting();
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    assert_eq!(total.load(Ordering::SeqCst), 3, "one probe each during the scan");

    h.invalidate(Invalidation::Rescan).await.unwrap();
    settle(&h).await;
    engine.shutdown().await;

    let counts = per_repo.lock().unwrap();
    for snap in &snaps {
        let n = counts[&snap.id];
        assert_eq!(n, 2, "{} was probed {n} times, not twice", snap.id.name());
    }
    assert_eq!(total.load(Ordering::SeqCst), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rescan_starts_no_discovery_walk() {
    // With nested discovery on, a walk rooted at a repository walks its whole
    // tree. A repository cloned inside a known one after the scan is something
    // only such a walk could find, so its staying unfound is what shows no
    // walk ran — the rescan asked for probes and nothing else.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 2);
    let (probe, per_repo, _) = counting();
    let engine = Engine::with_probe(Config { nested: true, ..config() }, probe);
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    assert_eq!(snaps.len(), 2);

    let origin = tmp.path().canonicalize().unwrap().join("origin.git");
    git(&repos.join("r00"), &["clone", origin.to_str().unwrap(), "inner"]);
    h.invalidate(Invalidation::Rescan).await.unwrap();
    settle(&h).await;

    let after = h.snapshot().await.unwrap();
    assert_eq!(
        after.iter().map(|s| s.id.name()).collect::<Vec<_>>(),
        vec!["r00", "r01"],
        "a walk found a repository the rescan was not asked to look for"
    );
    let counts = per_repo.lock().unwrap().clone();
    for snap in &snaps {
        assert_eq!(counts[&snap.id], 2, "{} was not re-probed", snap.id.name());
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rescan_during_a_job_probes_that_repository_once_the_job_finishes() {
    // A rescan is a definite request like any other: a repository holding a
    // job is not probed underneath it, and is owed its probe rather than
    // losing it. The probe after the job covers both.
    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 2);
    let (probe, per_repo, _) = counting();
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![repos.clone()], false).await.unwrap().snapshots;
    let (busy, idle) = (snaps[0].id.clone(), snaps[1].id.clone());

    let stall = Action::Custom {
        args: vec!["-c".into(), "alias.stall=!sh -c 'sleep 2'".into(), "stall".into()],
        network: false,
        mutating: true,
    };
    let plan = Plan {
        action: Some(stall.clone()),
        eligible: vec![(busy.clone(), stall.clone())],
        skipped: vec![],
        considered: 1,
        warning: None,
    };
    let mut events = h.subscribe();
    let batch = h.start_batch(plan, JobOrigin::User).await.unwrap();
    while !matches!(
        events.recv().await,
        Ok(Event::JobStateChanged { state: JobState::Running, .. })
    ) {}

    h.invalidate(Invalidation::Rescan).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    {
        let counts = per_repo.lock().unwrap();
        assert_eq!(counts[&idle], 2, "the idle repository was not re-probed");
        assert_eq!(counts[&busy], 1, "the busy repository was probed under its job");
    }

    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == batch) {}
    settle(&h).await;
    engine.shutdown().await;

    let counts = per_repo.lock().unwrap();
    assert_eq!(counts[&busy], 2, "the busy repository was not probed once, after its job");
    assert_eq!(counts[&idle], 2);
}

// ---- a discover walk that fails ------------------------------------------

/// Everything logged while it is the thread's subscriber, as text.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

// Single-threaded, so the actor runs on this thread and logs to this
// thread's subscriber.
#[tokio::test(flavor = "current_thread")]
async fn a_discover_walk_that_fails_is_logged_as_a_scan_s_would_be_and_announces_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let tmp = tempfile::tempdir().unwrap();
    let repos = clones(tmp.path(), 1);
    let locked = repos.join("locked");
    std::fs::create_dir_all(locked.join("inner")).unwrap();
    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![repos.clone()], false).await.unwrap();

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let mut events = h.subscribe();
    h.invalidate(Invalidation::Discover(locked.clone())).await.unwrap();
    settle(&h).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    let text = log.text();
    assert!(
        text.lines().any(|l| l.contains("DEBUG git_scylla_engine")
            && l.contains("discovery error=")
            && l.contains("locked")),
        "the walk's failure was not logged where a scan's is:\n{text}"
    );
    // A discover has no scan to carry its errors, so nothing is announced.
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, Event::ScanDone { .. } | Event::ScanProgress { .. }), "{event:?}");
    }
    assert_eq!(h.snapshot().await.unwrap().len(), 1);
    let stopped = tokio::time::timeout(Duration::from_secs(10), engine.shutdown()).await;
    assert!(stopped.is_ok(), "a failed discover left the engine busy");
}
