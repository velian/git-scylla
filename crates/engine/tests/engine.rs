//! The engine end to end.
//!
//! Everything here uses local bare repositories as remotes, so the whole suite
//! runs with no network

use git_scylla_core::{Action, BatchId, JobOrigin, JobState, PullMode, RepoId, SkipReason};
use git_scylla_discovery::DiscoveryError;
use git_scylla_engine::sched::Limits;
use git_scylla_engine::{
    plan, BatchStatus, Config, Engine, EngineHandle, Event, Plan, Policy, ScanId, ScanStatus,
    Selection, EVENT_BACKLOG,
};
use git_scylla_testkit::{git, hermetic_env};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::broadcast::error::TryRecvError;

struct Cloned {
    dir: PathBuf,
    repos: PathBuf,
}

fn clones(dir: &Path, n: usize) -> Cloned {
    std::fs::create_dir_all(dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let repos = dir.join("repos");
    let scratch = dir.join("scratch");
    for p in [&repos, &scratch] {
        std::fs::create_dir_all(p).unwrap();
    }
    git(&dir, &["init", "--bare", "-b", "main", "origin.git"]);
    let origin = dir.join("origin.git");
    let origin = origin.as_path();

    let seed = scratch.join("seed");
    git(&scratch, &["clone", origin.to_str().unwrap(), "seed"]);
    std::fs::write(seed.join("a.txt"), "one\n").unwrap();
    git(&seed, &["add", "a.txt"]);
    git(&seed, &["commit", "-m", "c1"]);
    git(&seed, &["push", "-u", "origin", "main"]);

    for i in 0..n {
        git(&repos, &["clone", origin.to_str().unwrap(), &format!("r{i:02}")]);
    }
    Cloned { dir, repos }
}

fn advance(c: &Cloned) {
    let seed = c.dir.join("scratch/seed");
    std::fs::write(seed.join("a.txt"), "two\n").unwrap();
    git(&seed, &["commit", "-am", "c2"]);
    git(&seed, &["push", "origin", "main"]);
}

fn config() -> Config {
    Config {
        extra_env: hermetic_env(),
        probe_timeout: Duration::from_secs(20),
        policy: Policy { max_snapshot_age: Duration::from_secs(86_400), ..Default::default() },
        ..Default::default()
    }
}

async fn run(h: &EngineHandle, p: Plan) -> Vec<git_scylla_core::Job> {
    let mut events = h.subscribe();
    let batch = h.start_batch(p, JobOrigin::User).await.unwrap();
    loop {
        match events.recv().await {
            Ok(Event::BatchDone { id, .. }) if id == batch => break,
            Ok(_) => {}
            Err(e) => panic!("event stream ended: {e}"),
        }
    }
    h.jobs(batch).await.unwrap()
}

async fn wait_until(
    h: &EngineHandle,
    within: Duration,
    pred: impl Fn(&[git_scylla_core::RepoSnapshot]) -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + within;
    while std::time::Instant::now() < deadline {
        if pred(&h.snapshot().await.unwrap()) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scan_finds_and_probes_every_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 5);
    let engine = Engine::start(config());
    let h = engine.handle();

    let snaps = h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap().snapshots;
    assert_eq!(snaps.len(), 5);
    assert!(snaps.iter().all(|s| s.is_trustworthy()));
    assert!(snaps.iter().all(|s| s.remotes.len() == 1));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scan_of_a_missing_root_finishes_rather_than_hanging() {
    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h
        .scan_to_completion(vec![PathBuf::from("/nope/nope/nope")], false)
        .await
        .unwrap()
        .snapshots;
    assert!(snaps.is_empty());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ff_only_partitions_exactly_as_expected() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 4);
    advance(&c);
    for name in ["r00", "r01", "r02"] {
        git(&c.repos.join(name), &["fetch"]);
    }
    std::fs::write(c.repos.join("r01/a.txt"), "local\n").unwrap();
    std::fs::write(c.repos.join("r02/b.txt"), "local\n").unwrap();
    git(&c.repos.join("r02"), &["add", "b.txt"]);
    git(&c.repos.join("r02"), &["commit", "-m", "local"]);

    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();

    let p = h.plan(Action::Pull { mode: PullMode::FfOnly }, Selection::All).await.unwrap();

    let name = |id: &RepoId| id.name().to_string();
    let eligible: HashSet<String> = p.eligible.iter().map(|(id, _)| name(id)).collect();
    let skipped: HashMap<String, SkipReason> =
        p.skipped.iter().map(|(id, why)| (name(id), why.clone())).collect();

    assert_eq!(eligible, HashSet::from(["r00".to_string()]));
    assert_eq!(skipped["r01"], SkipReason::DirtyWorktree);
    assert_eq!(skipped["r02"], SkipReason::Diverged);
    assert_eq!(skipped["r03"], SkipReason::UpToDate);
    assert_eq!(p.selected(), 4);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn twenty_fetches_complete_with_retrievable_transcripts() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 20);
    advance(&c);

    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();

    let p = h.plan(Action::Fetch { prune: true, tags: false }, Selection::All).await.unwrap();
    assert_eq!(p.eligible.len(), 20);

    let jobs = run(&h, p).await;
    assert_eq!(jobs.len(), 20);
    for job in &jobs {
        assert_eq!(job.state, JobState::Ok, "{} -> {:?}", job.repo, job.state);
        // Fetch does not mutate, so no head_before is recorded.
        assert!(job.head_before.is_none());
        assert_eq!(job.steps.len(), 1);
        // The transcript is retrievable afterwards, by job id.
        let log = h.job_log(job.id).await.unwrap();
        assert_eq!(log.len(), job.log.len());
    }

    let settled = wait_until(&h, Duration::from_secs(20), |snaps| {
        snaps.len() == 20
            && snaps.iter().all(|s| s.upstream.as_ref().and_then(|u| u.behind()) == Some(1))
    })
    .await;
    assert!(
        settled,
        "the re-probes never reported the fetched state: {:?}",
        h.snapshot()
            .await
            .unwrap()
            .iter()
            .map(|s| (s.id.name().to_string(), s.upstream.as_ref().and_then(|u| u.behind())))
            .collect::<Vec<_>>()
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_mutating_job_records_head_before() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 3);
    advance(&c);
    for i in 0..3 {
        git(&c.repos.join(format!("r{i:02}")), &["fetch"]);
    }

    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();

    let p = h.plan(Action::Pull { mode: PullMode::FfOnly }, Selection::All).await.unwrap();
    assert_eq!(p.eligible.len(), 3);
    let jobs = run(&h, p).await;

    for job in &jobs {
        assert_eq!(job.state, JobState::Ok, "{:?}", job.state);
        let head = job.head_before.as_ref().expect("a pull must record head_before");
        // It is the commit the repository was on, not the one it moved to.
        let now = git(&c.repos.join(job.repo.name()), &["rev-parse", "HEAD"]);
        assert_ne!(head.as_str(), now, "HEAD should have moved");
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unborn_repository_records_no_head_before() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let repo = dir.join("repos/unborn");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main", "."]);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();

    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![dir.join("repos")], false).await.unwrap().snapshots;
    assert_eq!(snaps.len(), 1);

    let action = Action::Commit { message: "first".into(), stage_all: true, no_verify: false };
    let t = plan(
        &action,
        &snaps,
        &Selection::All,
        std::time::SystemTime::now(),
        &config().policy,
        true,
    );
    let p = git_scylla_engine::resolve(t, &snaps, &git_scylla_engine::RefAnswers::new());
    assert_eq!(p.eligible.len(), 1, "an unborn repository with content can commit");

    let jobs = run(&h, p).await;
    assert_eq!(jobs[0].state, JobState::Ok, "{:?}", jobs[0].state);
    assert!(jobs[0].head_before.is_none(), "no commit existed to record");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_remote_fails_fast_without_stalling_the_batch() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 5);
    let broken = c.repos.join("r00");
    git(&broken, &["remote", "set-url", "origin", "https://127.0.0.1:1/nope.git"]);

    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();

    let p = h.plan(Action::Fetch { prune: false, tags: false }, Selection::All).await.unwrap();
    assert_eq!(p.eligible.len(), 5);

    let started = std::time::Instant::now();
    let jobs = run(&h, p).await;
    let elapsed = started.elapsed();

    let by_name: HashMap<String, &git_scylla_core::Job> =
        jobs.iter().map(|j| (j.repo.name().to_string(), j)).collect();
    assert!(matches!(by_name["r00"].state, JobState::Failed { .. }), "{:?}", by_name["r00"].state);
    for name in ["r01", "r02", "r03", "r04"] {
        assert_eq!(by_name[name].state, JobState::Ok, "{name} was dragged down");
    }
    assert!(elapsed < Duration::from_secs(10), "the batch took {elapsed:?}");
    assert!(!by_name["r00"].log.is_empty());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_will_not_finish_is_killed_by_its_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 2);
    let engine = Engine::start(Config {
        limits: Limits {
            network: 4,
            per_host: 4,
            network_timeout: Duration::from_millis(600),
            ..Default::default()
        },
        ..config()
    });
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap().snapshots;

    let stall = Action::Custom {
        args: vec!["-c".into(), "alias.stall=!sh -c 'sleep 30'".into(), "stall".into()],
        network: true,
        mutating: true,
    };
    let p = Plan {
        action: Some(stall.clone()),
        eligible: snaps.iter().map(|s| (s.id.clone(), stall.clone())).collect(),
        skipped: vec![],
        considered: snaps.len(),
        warning: None,
    };

    let started = std::time::Instant::now();
    let jobs = run(&h, p).await;
    let elapsed = started.elapsed();

    assert_eq!(jobs.len(), 2);
    assert!(
        jobs.iter().all(|j| matches!(j.state, JobState::Failed { .. })),
        "{:?}",
        jobs.iter().map(|j| &j.state).collect::<Vec<_>>()
    );
    assert!(elapsed < Duration::from_secs(6), "took {elapsed:?}");
    assert!(jobs[0].log.iter().any(|l| l.text.contains("timed out")), "{:?}", jobs[0].log);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_job_past_its_own_deadline_is_killed_and_says_how_long_it_had() {
    // A minute is generous, not unbounded: a hung local command still stops
    // holding its repository. Shortened here so the test does not wait it out.
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 1);
    let engine = Engine::start(Config {
        limits: Limits { local_timeout: Duration::from_millis(700), ..Default::default() },
        ..config()
    });
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap().snapshots;

    let stall = Action::Custom {
        args: vec!["-c".into(), "alias.stall=!sh -c 'sleep 30'".into(), "stall".into()],
        network: false,
        mutating: true,
    };
    let p = Plan {
        action: Some(stall.clone()),
        eligible: snaps.iter().map(|s| (s.id.clone(), stall.clone())).collect(),
        skipped: vec![],
        considered: snaps.len(),
        warning: None,
    };

    let started = std::time::Instant::now();
    let jobs = run(&h, p).await;
    let elapsed = started.elapsed();

    assert_eq!(jobs.len(), 1);
    assert!(matches!(jobs[0].state, JobState::Failed { .. }), "{:?}", jobs[0].state);
    assert!(elapsed < Duration::from_secs(6), "took {elapsed:?}");
    assert!(
        jobs[0].log.iter().any(|l| l.text.contains("timed out after 0.7s")),
        "{:?}",
        jobs[0].log
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_jobs_for_one_repository_never_run_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 2);

    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();

    let mut events = h.subscribe();
    let action = Action::Fetch { prune: false, tags: false };
    let p1 = h.plan(action.clone(), Selection::All).await.unwrap();
    let p2 = h.plan(action.clone(), Selection::All).await.unwrap();
    let b1 = h.start_batch(p1, JobOrigin::User).await.unwrap();
    let b2 = h.start_batch(p2, JobOrigin::User).await.unwrap();

    let mut running: HashMap<RepoId, usize> = HashMap::new();
    let mut peak = 0usize;
    let mut done = HashSet::new();
    while done.len() < 2 {
        match events.recv().await.unwrap() {
            Event::JobStateChanged { repo, state, .. } => match state {
                JobState::Running => {
                    let n = running.entry(repo.clone()).or_default();
                    *n += 1;
                    peak = peak.max(*n);
                }
                s if s.is_terminal() => {
                    if let Some(n) = running.get_mut(&repo) {
                        *n = n.saturating_sub(1);
                    }
                }
                _ => {}
            },
            Event::BatchDone { id, .. } => {
                done.insert(id);
            }
            _ => {}
        }
    }
    assert!(done.contains(&b1) && done.contains(&b2));
    assert_eq!(peak, 1, "two jobs ran against one repository at the same time");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_batch_leaves_no_orphaned_processes() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 3);
    let marker_dir = c.dir.join("markers");
    std::fs::create_dir_all(&marker_dir).unwrap();

    let script = c.dir.join("stubborn.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\ntrap '' TERM\nfor i in 1 2 3 4 5; do sleep 1; done\ntouch \"$1/$2\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let engine = Engine::start(Config {
        limits: Limits { network: 8, per_host: 8, local: 8, ..Default::default() },
        ..config()
    });
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap().snapshots;
    assert_eq!(snaps.len(), 3);

    let mut eligible = Vec::new();
    for s in &snaps {
        let action = Action::Custom {
            args: vec![
                "-c".into(),
                format!(
                    "alias.stall=!{} {} {}",
                    script.display(),
                    marker_dir.display(),
                    s.id.name()
                ),
                "stall".into(),
            ],
            network: true,
            mutating: true,
        };
        eligible.push((s.id.clone(), action));
    }
    let p = Plan {
        action: Some(eligible[0].1.clone()),
        eligible,
        skipped: vec![],
        considered: snaps.len(),
        warning: None,
    };

    let mut events = h.subscribe();
    let batch = h.start_batch(p, JobOrigin::User).await.unwrap();
    let mut running = 0;
    while running < 3 {
        if let Ok(Event::JobStateChanged { state: JobState::Running, .. }) = events.recv().await {
            running += 1;
        }
    }
    h.cancel_batch(batch).await.unwrap();

    loop {
        match events.recv().await.unwrap() {
            Event::BatchDone { id, .. } if id == batch => break,
            _ => {}
        }
    }
    let jobs = h.jobs(batch).await.unwrap();
    assert!(
        jobs.iter().all(|j| j.state == JobState::Cancelled),
        "{:?}",
        jobs.iter().map(|j| &j.state).collect::<Vec<_>>()
    );

    tokio::time::sleep(Duration::from_secs(6)).await;
    let survivors: Vec<_> = std::fs::read_dir(&marker_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .collect();
    assert!(survivors.is_empty(), "these outlived the cancelled batch: {survivors:?}");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_marks_queued_jobs_cancelled_without_running_them() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 6);
    let engine = Engine::start(Config {
        limits: Limits { network: 1, per_host: 1, ..Default::default() },
        ..config()
    });
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();

    let mut events = h.subscribe();
    let p = h.plan(Action::Fetch { prune: false, tags: false }, Selection::All).await.unwrap();
    let batch = h.start_batch(p, JobOrigin::User).await.unwrap();
    loop {
        if let Ok(Event::JobStateChanged { state: JobState::Running, .. }) = events.recv().await {
            break;
        }
    }
    h.cancel_batch(batch).await.unwrap();
    loop {
        if let Ok(Event::BatchDone { id, .. }) = events.recv().await {
            if id == batch {
                break;
            }
        }
    }

    let jobs = h.jobs(batch).await.unwrap();
    assert_eq!(jobs.len(), 6);
    let cancelled = jobs.iter().filter(|j| j.state == JobState::Cancelled).count();
    assert!(cancelled >= 5, "expected most of the batch cancelled, got {cancelled}");
    assert!(jobs.iter().all(|j| j.state.is_terminal()), "a job was left queued or running");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_queued_job_does_not_free_a_repository_another_job_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 1);
    let engine = Engine::start(Config {
        limits: Limits { network: 8, per_host: 8, local: 8, ..Default::default() },
        ..config()
    });
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap().snapshots;
    let repo = snaps[0].id.clone();

    let stall = Action::Custom {
        args: vec!["-c".into(), "alias.stall=!sh -c 'sleep 4'".into(), "stall".into()],
        network: true,
        mutating: true,
    };
    let quick = Action::Custom {
        args: vec!["rev-parse".into(), "HEAD".into()],
        network: true,
        mutating: true,
    };
    let against = |a: &Action| Plan {
        action: Some(a.clone()),
        eligible: vec![(repo.clone(), a.clone())],
        skipped: vec![],
        considered: 1,
        warning: None,
    };

    let mut events = h.subscribe();
    let holder = h.start_batch(against(&stall), JobOrigin::User).await.unwrap();
    loop {
        if let Ok(Event::JobStateChanged { batch, state: JobState::Running, .. }) =
            events.recv().await
        {
            if batch == Some(holder) {
                break;
            }
        }
    }

    let cancelled = h.start_batch(against(&quick), JobOrigin::User).await.unwrap();
    h.cancel_batch(cancelled).await.unwrap();

    let waiter = h.start_batch(against(&quick), JobOrigin::User).await.unwrap();

    let mut holder_done = false;
    loop {
        match events.recv().await.unwrap() {
            Event::JobStateChanged { batch, state, .. } if batch == Some(holder) => {
                holder_done |= state.is_terminal();
            }
            Event::JobStateChanged { batch, state: JobState::Running, .. }
                if batch == Some(waiter) =>
            {
                assert!(holder_done, "a second job started in {repo} while the first was running");
            }
            Event::BatchDone { id, .. } if id == waiter => break,
            _ => {}
        }
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_job_causes_exactly_one_reprobe() {
    use git_scylla_probe::{
        BoxFuture, GitCliProbe, Probe, ProbeRequest, RefAnswer, RefError, RefQuery, RefRequest,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Counting {
        inner: GitCliProbe,
        counts: Arc<std::sync::Mutex<HashMap<PathBuf, usize>>>,
        total: Arc<AtomicUsize>,
    }
    impl Probe for Counting {
        fn probe<'a>(&'a self, req: ProbeRequest) -> BoxFuture<'a, git_scylla_core::RepoSnapshot> {
            *self.counts.lock().unwrap().entry(req.found.path.clone()).or_default() += 1;
            self.total.fetch_add(1, Ordering::SeqCst);
            self.inner.probe(req)
        }

        fn refs<'a>(
            &'a self,
            repos: Vec<RefRequest>,
            query: RefQuery,
        ) -> BoxFuture<'a, Vec<Result<RefAnswer, RefError>>> {
            self.inner.refs(repos, query)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 3);
    advance(&c);

    let counts = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let total = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(Counting {
        inner: GitCliProbe::hermetic(),
        counts: counts.clone(),
        total: total.clone(),
    });
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();
    assert_eq!(total.load(Ordering::SeqCst), 3, "one probe each during the scan");

    let p = h.plan(Action::Fetch { prune: false, tags: false }, Selection::All).await.unwrap();
    let jobs = run(&h, p).await;
    assert!(jobs.iter().all(|j| j.state == JobState::Ok));

    tokio::time::sleep(Duration::from_millis(300)).await;
    let per_repo = counts.lock().unwrap().clone();
    for (path, n) in &per_repo {
        assert_eq!(*n, 2, "{} was probed {n} times, expected scan + one re-probe", path.display());
    }
    assert_eq!(total.load(Ordering::SeqCst), 6);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_network_cap_bounds_concurrent_children() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 20);
    let engine = Engine::start(Config {
        limits: Limits { network: 4, per_host: 4, ..Default::default() },
        ..config()
    });
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();

    let mut events = h.subscribe();
    let p = h.plan(Action::Fetch { prune: false, tags: false }, Selection::All).await.unwrap();
    let batch = h.start_batch(p, JobOrigin::User).await.unwrap();

    let (mut live, mut peak) = (0i64, 0i64);
    loop {
        match events.recv().await.unwrap() {
            Event::JobStateChanged { state: JobState::Running, .. } => {
                live += 1;
                peak = peak.max(live);
            }
            Event::JobStateChanged { state, .. } if state.is_terminal() => live -= 1,
            Event::BatchDone { id, .. } if id == batch => break,
            _ => {}
        }
    }
    assert!(peak <= 4, "peak concurrency was {peak}, cap is 4");
    assert!(peak > 1, "the cap should not have serialized everything");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_with_nothing_eligible_finishes_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 2);
    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();

    let p = h.plan(Action::Pull { mode: PullMode::FfOnly }, Selection::All).await.unwrap();
    assert!(p.is_empty());
    let jobs = run(&h, p).await;
    assert_eq!(jobs.len(), 2);
    assert!(jobs.iter().all(|j| matches!(j.state, JobState::Skipped { .. })));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_scan_stops_and_still_reports_done() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 3);
    let engine = Engine::start(config());
    let h = engine.handle();

    let mut events = h.subscribe();
    let id = h.start_scan(vec![c.repos.clone()], false).await.unwrap();
    h.cancel_scan(id).await.unwrap();
    loop {
        match events.recv().await.unwrap() {
            Event::ScanDone { scan, .. } if scan == id => break,
            _ => {}
        }
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_concurrent_scans_keep_separate_accounts() {
    let tmp = tempfile::tempdir().unwrap();
    let a = clones(&tmp.path().join("a"), 4);
    let b = clones(&tmp.path().join("b"), 7);

    let engine = Engine::start(config());
    let h = engine.handle();
    let mut events = h.subscribe();

    let id_a = h.start_scan(vec![a.repos.clone()], false).await.unwrap();
    let id_b = h.start_scan(vec![b.repos.clone()], false).await.unwrap();
    assert_ne!(id_a, id_b);

    let mut peak: HashMap<_, (usize, usize)> = HashMap::new();
    let mut done = HashSet::new();
    while done.len() < 2 {
        match events.recv().await.unwrap() {
            Event::ScanProgress { scan, found, probed } => {
                let e = peak.entry(scan).or_default();
                e.0 = e.0.max(found);
                e.1 = e.1.max(probed);
                assert!(probed <= found, "{scan}: probed {probed} > found {found}");
            }
            Event::ScanDone { scan, .. } => {
                done.insert(scan);
            }
            _ => {}
        }
    }
    assert!(done.contains(&id_a) && done.contains(&id_b));
    assert_eq!(peak[&id_a], (4, 4), "scan a");
    assert_eq!(peak[&id_b], (7, 7), "scan b");

    assert_eq!(h.snapshot().await.unwrap().len(), 11);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scan_alongside_a_batch_settles_on_its_own_repositories() {
    let tmp = tempfile::tempdir().unwrap();
    let running = clones(&tmp.path().join("running"), 6);
    let fresh = clones(&tmp.path().join("fresh"), 6);

    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![running.repos.clone()], false).await.unwrap();

    let p = h.plan(Action::Fetch { prune: false, tags: false }, Selection::All).await.unwrap();
    assert_eq!(p.eligible.len(), 6);
    let mut events = h.subscribe();
    let batch = h.start_batch(p, JobOrigin::User).await.unwrap();
    let scan = h.start_scan(vec![fresh.repos.clone()], false).await.unwrap();

    let mut scan_done_at: Option<usize> = None;
    let mut upserted = 0usize;
    let mut batch_done = false;
    loop {
        match events.recv().await.unwrap() {
            Event::ReposUpserted(v) => upserted += v.len(),
            Event::ScanDone { scan: done, .. } if done == scan => scan_done_at = Some(upserted),
            Event::BatchDone { id, .. } if id == batch => batch_done = true,
            _ => {}
        }
        if scan_done_at.is_some() && batch_done {
            break;
        }
    }
    assert!(scan_done_at.is_some());

    let snaps = h.snapshot().await.unwrap();
    for i in 0..6 {
        let want = fresh.repos.join(format!("r{i:02}"));
        assert!(snaps.iter().any(|s| s.path == want), "{} missing after ScanDone", want.display());
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scan_settles_even_when_discovered_paths_vanish_underneath_it() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 30);

    let engine = Engine::start(config());
    let h = engine.handle();
    let mut events = h.subscribe();
    let scan = h.start_scan(vec![c.repos.clone()], false).await.unwrap();

    let repos = c.repos.clone();
    tokio::task::spawn_blocking(move || {
        for i in (0..30).step_by(2) {
            let _ = std::fs::remove_dir_all(repos.join(format!("r{i:02}")));
        }
    })
    .await
    .unwrap();

    let settled = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(Event::ScanDone { scan: done, .. }) = events.recv().await {
                if done == scan {
                    return;
                }
            }
        }
    })
    .await;
    assert!(settled.is_ok(), "the scan never settled");
    let stopped = tokio::time::timeout(Duration::from_secs(30), engine.shutdown()).await;
    assert!(stopped.is_ok(), "shutdown hung");
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_repo_re_reads_one_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 3);
    advance(&c);

    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap().snapshots;
    assert!(snaps.iter().all(|s| s.upstream.as_ref().and_then(|u| u.behind()) == Some(0)));

    let target = c.repos.join("r00");
    git(&target, &["fetch"]);
    let id = snaps.iter().find(|s| s.path == target).unwrap().id.clone();

    h.refresh_repo(id.clone()).await.unwrap();
    let updated = wait_until(&h, Duration::from_secs(10), |snaps| {
        snaps.iter().find(|s| s.id == id).and_then(|s| s.upstream.as_ref().and_then(|u| u.behind()))
            == Some(1)
    })
    .await;
    assert!(updated, "refresh_repo did not re-read the repository");

    let others = h.snapshot().await.unwrap();
    for s in others.iter().filter(|s| s.id != id) {
        assert_eq!(s.upstream.as_ref().and_then(|u| u.behind()), Some(0), "{}", s.path.display());
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn refreshing_a_repository_the_engine_does_not_know_is_a_no_op() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 1);
    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();
    h.refresh_repo(git_scylla_core::RepoId::from_canonical("/nope/nope")).await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(10), engine.shutdown()).await;
    assert!(stopped.is_ok(), "an unknown refresh left the engine busy");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_directory_is_reported_rather_than_looking_like_an_empty_root() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let root = dir.join("root");
    let locked = root.join("locked");
    std::fs::create_dir_all(locked.join("inner")).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

    let engine = Engine::start(config());
    let h = engine.handle();
    let outcome = h.scan_to_completion(vec![root.clone()], false).await.unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(outcome.snapshots.is_empty(), "nothing readable to find");
    assert!(
        outcome.errors.iter().any(|e| matches!(
            e,
            git_scylla_discovery::DiscoveryError::Unreadable { path, .. } if path.ends_with("locked")
        )),
        "an empty result with no explanation is the failure this prevents: {:?}",
        outcome.errors
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_genuinely_empty_root_reports_no_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let root = dir.join("empty");
    std::fs::create_dir_all(root.join("just/plain/folders")).unwrap();

    let engine = Engine::start(config());
    let outcome = engine.handle().scan_to_completion(vec![root], false).await.unwrap();
    assert!(outcome.snapshots.is_empty());
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_event_stream_alone_is_enough_to_build_the_drawer() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 3);
    advance(&c);
    for name in ["r00", "r01", "r02"] {
        git(&c.repos.join(name), &["fetch"]);
    }
    std::fs::write(c.repos.join("r00/a.txt"), "changed\n").unwrap();

    let engine = Engine::start(config());
    let h = engine.handle();
    h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap();

    let mut events = h.subscribe();
    let p = h.plan(Action::Pull { mode: PullMode::Rebase }, Selection::All).await.unwrap();
    assert_eq!(p.eligible.len(), 2, "two behind and clean");
    assert_eq!(p.skipped.len(), 1, "one dirty");

    let started = h.start_batch(p, JobOrigin::User).await.unwrap();

    let mut rows: HashMap<git_scylla_core::JobId, (RepoId, JobState)> = HashMap::new();
    let mut batches: HashSet<git_scylla_core::BatchId> = HashSet::new();
    let mut seen_queued = 0;
    let summary;
    loop {
        match events.recv().await.unwrap() {
            Event::JobStateChanged { id, batch, origin, repo, state } => {
                assert_eq!(origin, JobOrigin::User);
                batches.insert(batch.expect("a batch job says which batch"));
                if state == JobState::Queued {
                    assert!(!rows.contains_key(&id), "{id} announced itself twice");
                    seen_queued += 1;
                }
                rows.insert(id, (repo, state));
            }
            Event::BatchDone { id, summary: s } if id == started => {
                summary = s;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(rows.len(), 3);
    let repos: HashSet<&RepoId> = rows.values().map(|(r, _)| r).collect();
    assert_eq!(repos.len(), 3, "one row per repository, not per state change");
    assert_eq!(batches, HashSet::from([started]), "every row attributed to the batch");
    assert_eq!(seen_queued, 2, "the two eligible jobs announced themselves before running");

    let s = summary;
    assert_eq!(s.ok, 2);
    assert_eq!(s.skipped, 1);
    assert_eq!(s.failed, 0);
    let states: Vec<&JobState> = rows.values().map(|(_, s)| s).collect();
    assert_eq!(states.iter().filter(|s| ***s == JobState::Ok).count(), s.ok);
    assert_eq!(states.iter().filter(|s| matches!(s, JobState::Skipped { .. })).count(), s.skipped);
    engine.shutdown().await;
}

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

#[tokio::test(flavor = "multi_thread")]
async fn a_subscriber_that_falls_behind_can_still_learn_a_batch_finished() {
    let engine = Engine::start(config());
    let h = engine.handle();
    let mut events = h.subscribe();
    let batch = h.start_batch(skipping(1), JobOrigin::User).await.unwrap();
    h.start_batch(skipping(EVENT_BACKLOG + 1), JobOrigin::User).await.unwrap();

    // Everything there is to read, read: the batch's own event is not in it.
    let mut lagged = false;
    loop {
        match events.try_recv() {
            Ok(Event::BatchDone { id, .. }) => assert_ne!(id, batch, "the event survived"),
            Ok(_) => {}
            Err(TryRecvError::Lagged(_)) => lagged = true,
            Err(_) => break,
        }
    }
    assert!(lagged, "the subscriber was never told it had fallen behind");

    match h.batch_status(batch).await.unwrap() {
        BatchStatus::Finished(summary) => {
            assert_eq!((summary.skipped, summary.pending), (1, 0));
        }
        other => panic!("expected the batch finished, got {other:?}"),
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_with_a_job_still_running_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 1);
    let engine = Engine::start(config());
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![c.repos.clone()], false).await.unwrap().snapshots;

    let stall = Action::Custom {
        args: vec!["-c".into(), "alias.stall=!sh -c 'sleep 30'".into(), "stall".into()],
        network: false,
        mutating: false,
    };
    let p = Plan {
        action: Some(stall.clone()),
        eligible: vec![(snaps[0].id.clone(), stall)],
        skipped: vec![],
        considered: 1,
        warning: None,
    };
    let batch = h.start_batch(p, JobOrigin::User).await.unwrap();
    assert_eq!(h.batch_status(batch).await.unwrap(), BatchStatus::Running);

    h.cancel_batch(batch).await.unwrap();
    let finished = async {
        loop {
            if let BatchStatus::Finished(summary) = h.batch_status(batch).await.unwrap() {
                return summary;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let summary = tokio::time::timeout(Duration::from_secs(10), finished).await.unwrap();
    assert_eq!((summary.cancelled, summary.pending), (1, 0));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_or_scan_never_started_is_unknown() {
    let engine = Engine::start(config());
    let h = engine.handle();
    assert_eq!(h.batch_status(BatchId(99)).await.unwrap(), BatchStatus::Unknown);
    assert_eq!(h.scan_status(ScanId(99)).await.unwrap(), ScanStatus::Unknown);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scan_can_be_asked_whether_it_has_settled() {
    use git_scylla_probe::{
        BoxFuture, GitCliProbe, Probe, ProbeRequest, RefAnswer, RefError, RefQuery, RefRequest,
    };
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    /// A probe that answers only once the test lets it, so the scan waiting
    /// on it is running for as long as the test needs it to be.
    struct Gated {
        inner: GitCliProbe,
        gate: Arc<Semaphore>,
    }
    impl Probe for Gated {
        fn probe<'a>(&'a self, req: ProbeRequest) -> BoxFuture<'a, git_scylla_core::RepoSnapshot> {
            Box::pin(async move {
                let _permit = self.gate.acquire().await.unwrap();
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

    let tmp = tempfile::tempdir().unwrap();
    let c = clones(tmp.path(), 1);
    let gate = Arc::new(Semaphore::new(0));
    let probe = Arc::new(Gated { inner: GitCliProbe::hermetic(), gate: Arc::clone(&gate) });
    let engine = Engine::with_probe(config(), probe);
    let h = engine.handle();

    let id = h.start_scan(vec![c.repos.clone(), PathBuf::from("/nope/nope")], false).await.unwrap();
    assert_eq!(h.scan_status(id).await.unwrap(), ScanStatus::Running);

    gate.add_permits(1);
    let settled = async {
        loop {
            if let ScanStatus::Settled(errors) = h.scan_status(id).await.unwrap() {
                return errors;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let errors = tokio::time::timeout(Duration::from_secs(10), settled).await.unwrap();
    assert_eq!(errors, vec![DiscoveryError::UnusableRoot(PathBuf::from("/nope/nope"))]);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_concurrent_scans_each_settle_with_their_own_errors() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let a = clones(&tmp.path().join("a"), 2);
    let b = clones(&tmp.path().join("b"), 3);
    let locked = a.repos.join("locked");
    std::fs::create_dir_all(locked.join("inner")).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

    let engine = Engine::start(config());
    let h = engine.handle();
    let mut events = h.subscribe();
    let id_a = h.start_scan(vec![a.repos.clone()], false).await.unwrap();
    let id_b = h.start_scan(vec![b.repos.clone()], false).await.unwrap();

    let mut errors: HashMap<ScanId, Vec<DiscoveryError>> = HashMap::new();
    while errors.len() < 2 {
        if let Event::ScanDone { scan, errors: e } = events.recv().await.unwrap() {
            assert!(errors.insert(scan, e).is_none(), "{scan} settled twice");
        }
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        matches!(&errors[&id_a][..], [DiscoveryError::Unreadable { path, .. }] if *path == locked),
        "scan a: {:?}",
        errors[&id_a]
    );
    assert!(errors[&id_b].is_empty(), "scan b took scan a's errors: {:?}", errors[&id_b]);
    assert_eq!(h.scan_status(id_a).await.unwrap(), ScanStatus::Settled(errors[&id_a].clone()));
    assert_eq!(h.scan_status(id_b).await.unwrap(), ScanStatus::Settled(Vec::new()));
    assert_eq!(h.snapshot().await.unwrap().len(), 5);
    engine.shutdown().await;
}
