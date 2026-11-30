//! Automatic fetching, against the engine.

use git_scylla_core::{
    Action, FetchHealth, FetchSchedule, JobOrigin, JobState, Network, Outage, ProbeOutcome, Remote,
    RepoId, RepoKind, RepoSnapshot, SkipReason,
};
use git_scylla_engine::{
    Config, Engine, EngineHandle, Event, FetchPolicy, FixedRoute, Plan, Policy, Route, Selection,
    BACKGROUND_FETCH,
};
use git_scylla_probe::{BoxFuture, Probe, ProbeRequest, RefAnswer, RefError, RefQuery, RefRequest};
use git_scylla_testkit::{git, hermetic_env};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

struct World {
    dir: PathBuf,
    repos: PathBuf,
}

fn world(dir: &Path, n: usize) -> World {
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
    World { dir, repos }
}

impl World {
    /// Point every repository at a remote that fails the way a machine with no
    /// network fails.
    ///
    /// `ext::` runs a command instead of opening a socket, so the outage is
    /// real git output with no DNS, no socket and nothing to flake. Returns
    /// the URLs it replaced, so the network can be brought back.
    fn go_offline(&self) -> Vec<(PathBuf, String)> {
        let script = self.dir.join("offline.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"ssh: connect to host git.example port 22: Network is unreachable\" >&2\nexit 128\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut was = Vec::new();
        for repo in self.paths() {
            was.push((repo.clone(), git(&repo, &["remote", "get-url", "origin"])));
            git(&repo, &["remote", "set-url", "origin", &format!("ext::{}", script.display())]);
        }
        was
    }

    /// Give every repository a remote that reads as *somewhere else* while
    /// still serving this disk.
    ///
    /// A clone from a path has no host, and a repository with no host is not
    /// held for want of a network — correctly, since it never needed one. To
    /// test what *is* held, the remotes have to look remote. `ext::` runs
    /// git's own `upload-pack`, so these fetch for real.
    fn hosted_remotes(&self) {
        let origin = self.dir.join("origin.git");
        for repo in self.paths() {
            let url = format!("ext::git upload-pack {}", origin.display());
            git(&repo, &["remote", "set-url", "origin", &url]);
        }
    }

    fn come_back(&self, was: &[(PathBuf, String)]) {
        for (repo, url) in was {
            git(repo, &["remote", "set-url", "origin", url]);
        }
    }

    fn paths(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = std::fs::read_dir(&self.repos)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        out.sort();
        out
    }

    fn advance(&self) {
        let seed = self.dir.join("scratch/seed");
        let n = std::fs::read_to_string(seed.join("a.txt")).unwrap().len();
        std::fs::write(seed.join("a.txt"), format!("{n}\n")).unwrap();
        git(&seed, &["commit", "-am", "next"]);
        git(&seed, &["push", "origin", "main"]);
    }
}

fn config(interval: Duration) -> Config {
    Config {
        extra_env: hermetic_env()
            .into_iter()
            .chain([
                // For `World::go_offline`. Inert for every other test here.
                ("GIT_CONFIG_COUNT".into(), "1".into()),
                ("GIT_CONFIG_KEY_0".into(), "protocol.ext.allow".into()),
                ("GIT_CONFIG_VALUE_0".into(), "always".into()),
            ])
            .collect(),
        probe_timeout: Duration::from_secs(20),
        policy: Policy { max_snapshot_age: Duration::from_secs(86_400), ..Default::default() },
        fetch: FetchPolicy { interval, jitter_pct: 0, ..FetchPolicy::default() },
        fetch_tick: Duration::from_millis(200),
        ..Default::default()
    }
}

async fn wait_for(
    h: &EngineHandle,
    within: Duration,
    pred: impl Fn(&[git_scylla_core::RepoSnapshot]) -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + within;
    while std::time::Instant::now() < deadline {
        if pred(&h.snapshot().await.unwrap()) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn behind_catches_up_with_no_user_action_at_all() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 3);
    let engine = Engine::start(config(Duration::from_millis(300)));
    let h = engine.handle();

    let snaps = h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap().snapshots;
    assert_eq!(snaps.len(), 3);
    assert!(snaps.iter().all(|s| s.upstream.as_ref().unwrap().behind() == Some(0)));

    w.advance();

    assert!(
        wait_for(&h, Duration::from_secs(30), |snaps| {
            snaps.iter().all(|s| s.upstream.as_ref().and_then(|u| u.behind()) == Some(1))
        })
        .await,
        "the working set never noticed the push"
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_initial_scan_issues_no_network_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 4);
    let engine = Engine::start(config(Duration::from_millis(200)));
    let h = engine.handle();

    let mut events = h.subscribe();
    let scan = h.start_scan(vec![w.repos.clone()], false).await.unwrap();
    loop {
        match events.recv().await.unwrap() {
            Event::ScanDone { scan: id, .. } if id == scan => break,
            Event::JobStateChanged { id, repo, .. } => {
                panic!("job {id:?} against {} ran before the scan settled", repo.name())
            }
            _ => continue,
        }
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_records_its_outcome_against_the_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 1);
    let engine = Engine::start(config(Duration::from_millis(300)));
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    assert!(
        wait_for(&h, Duration::from_secs(20), |snaps| {
            snaps[0].fetch.last_success.is_some()
                && matches!(snaps[0].fetch.schedule, FetchSchedule::Due(_))
        })
        .await,
        "a successful background fetch left no trace on the repository"
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_remote_backs_off_and_keeps_its_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 1);
    let repo = w.repos.join("r00");
    let nowhere = w.dir.join("not-a-repo");
    std::fs::create_dir_all(&nowhere).unwrap();
    git(&repo, &["remote", "set-url", "origin", nowhere.to_str().unwrap()]);

    let engine = Engine::start(config(Duration::from_millis(200)));
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    assert!(
        wait_for(&h, Duration::from_secs(20), |snaps| {
            matches!(snaps[0].fetch.schedule, FetchSchedule::BackingOff { .. })
        })
        .await,
        "a failing remote was not backed off"
    );
    let snaps = h.snapshot().await.unwrap();
    match &snaps[0].fetch.schedule {
        FetchSchedule::BackingOff { failures, .. } => assert!(*failures >= 1),
        other => panic!("{other:?}"),
    }
    assert!(snaps[0].fetch.last_attempt.is_some());
    assert!(snaps[0].fetch.last_success.is_none());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_with_no_remote_is_disabled_rather_than_perpetually_failing() {
    let tmp = tempfile::tempdir().unwrap();
    let solo = tmp.path().join("repos/solo");
    std::fs::create_dir_all(&solo).unwrap();
    git(&solo, &["init", "-b", "main", "."]);
    std::fs::write(solo.join("a.txt"), "a\n").unwrap();
    git(&solo, &["add", "a.txt"]);
    git(&solo, &["commit", "-m", "c1"]);

    let root = tmp.path().join("repos").canonicalize().unwrap();
    let engine = Engine::start(config(Duration::from_millis(200)));
    let h = engine.handle();
    h.scan_to_completion(vec![root], false).await.unwrap();

    tokio::time::sleep(Duration::from_secs(2)).await;
    let snaps = h.snapshot().await.unwrap();
    assert_eq!(snaps[0].fetch.schedule, FetchSchedule::Disabled);
    assert!(snaps[0].fetch.last_attempt.is_none(), "it was attempted anyway");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn background_fetching_yields_while_a_user_batch_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 3);
    let engine = Engine::start(config(Duration::from_millis(150)));
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap().snapshots;

    let stall = Action::Custom {
        args: vec!["-c".into(), "alias.stall=!sh -c 'sleep 3'".into(), "stall".into()],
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
    let mut background = Vec::new();
    loop {
        match events.recv().await.unwrap() {
            Event::BatchDone { id, .. } if id == batch => break,
            Event::JobStateChanged { origin: JobOrigin::Background, repo, .. } => {
                background.push(repo)
            }
            _ => continue,
        }
    }
    assert!(background.is_empty(), "background work ran during a user batch: {background:?}");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_off_switch_means_nothing_fetches() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 2);
    let engine = Engine::start(Config {
        fetch: FetchPolicy { enabled: false, ..config(Duration::from_millis(100)).fetch },
        ..config(Duration::from_millis(100))
    });
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();
    w.advance();

    tokio::time::sleep(Duration::from_secs(2)).await;
    let snaps = h.snapshot().await.unwrap();
    assert!(snaps.iter().all(|s| s.fetch.last_attempt.is_none()), "something fetched anyway");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_users_own_fetch_clears_a_quarantine() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 1);
    let engine = Engine::start(Config {
        fetch: FetchPolicy { enabled: false, ..FetchPolicy::default() },
        ..config(Duration::from_secs(900))
    });
    let h = engine.handle();
    let snaps = h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap().snapshots;
    let id = snaps[0].id.clone();

    let plan = h
        .plan(
            Action::Fetch { prune: true, tags: false },
            git_scylla_engine::Selection::ids([id.clone()]),
        )
        .await
        .unwrap();
    assert_eq!(plan.eligible.len(), 1);
    let batch = h.start_batch(plan, JobOrigin::User).await.unwrap();
    let mut events = h.subscribe();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id: b, .. }) if b == batch) {
        if h.jobs(batch).await.unwrap().iter().all(|j| j.state == JobState::Ok) {
            break;
        }
    }

    assert!(
        wait_for(&h, Duration::from_secs(10), move |snaps| {
            snaps.iter().any(|s| s.id == id && s.fetch.last_success.is_some())
        })
        .await,
        "a manual fetch left no trace"
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_fetch_takes_the_ordinary_post_job_reprobe_path() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 1);
    let engine = Engine::start(config(Duration::from_millis(300)));
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();
    w.advance();

    assert!(
        wait_for(&h, Duration::from_secs(20), |snaps| {
            snaps[0].upstream.as_ref().and_then(|u| u.behind()) == Some(1)
        })
        .await,
        "the fetch happened but the row never caught up"
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_fetch_runs_the_action_it_was_judged_due_against() {
    // The other half is in `policy`: `due` judges against `BACKGROUND_FETCH`.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 2);
    let engine = Engine::start(config(Duration::from_millis(300)));
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    assert!(
        wait_for(&h, Duration::from_secs(20), |snaps| {
            snaps.iter().all(|s| s.fetch.last_attempt.is_some())
        })
        .await,
        "nothing was fetched in the background"
    );
    let ran = h.background_jobs().await.unwrap();
    assert!(!ran.is_empty());
    for job in ran {
        assert_eq!(job.action, BACKGROUND_FETCH, "{}", job.repo.name());
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shrinking_the_interval_pulls_a_scheduled_fetch_forward() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 1);
    let engine = Engine::start(config(Duration::from_secs(60)));
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    assert!(
        wait_for(&h, Duration::from_secs(20), |snaps| snaps[0].fetch.last_success.is_some()).await,
        "the first background fetch never completed"
    );

    h.set_fetch_interval(Duration::from_millis(300)).await.unwrap();
    w.advance();

    assert!(
        wait_for(&h, Duration::from_secs(10), |snaps| {
            snaps[0].upstream.as_ref().and_then(|u| u.behind()) == Some(1)
        })
        .await,
        "the shrunk interval was not honored until the original 60s interval had passed"
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lowering_the_interval_below_the_check_period_takes_effect() {
    // How often the engine looks for repositories that are due was worked out
    // from the interval it started with. Lowered well under that, a due
    // repository has to be fetched at the new pace, not the old one.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 1);
    let engine = Engine::start(Config {
        fetch_tick: Duration::from_secs(60),
        ..config(Duration::from_secs(60))
    });
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    w.advance();
    h.set_fetch_interval(Duration::from_millis(300)).await.unwrap();

    assert!(
        wait_for(&h, Duration::from_secs(10), |snaps| {
            snaps[0].upstream.as_ref().and_then(|u| u.behind()) == Some(1)
        })
        .await,
        "the lowered interval was only honoured at the original 60s check period"
    );
    engine.shutdown().await;
}

/// A routing table that counts how often it is asked. Every look for due
/// repositories asks it once, first thing, so the count is how often the
/// engine checks.
#[derive(Debug, Clone, Default)]
struct CountedRoute(Arc<AtomicUsize>);

impl CountedRoute {
    fn take(&self) -> usize {
        self.0.swap(0, Ordering::Relaxed)
    }
}

impl Route for CountedRoute {
    fn exists(&self) -> bool {
        self.0.fetch_add(1, Ordering::Relaxed);
        true
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn raising_the_interval_does_not_make_the_engine_check_more_often() {
    // Checked every 300ms while that is the interval. Raised to a minute, the
    // checks fall back to the one-second `fetch_tick`: no more often than
    // before, and not still at the pace of an interval that has gone.
    let route = CountedRoute::default();
    let engine = Engine::start(Config {
        routes: Arc::new(route.clone()),
        fetch_tick: Duration::from_secs(1),
        ..config(Duration::from_millis(300))
    });
    let h = engine.handle();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(route.take() >= 3, "the engine was not checking at the 300ms interval to begin with");

    h.set_fetch_interval(Duration::from_secs(60)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let checks = route.take();
    // Three at the one-second tick, and one for a check at the old pace that
    // may land before the raise is seen.
    assert!((1..=4).contains(&checks), "{checks} checks in 3s after raising the interval");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_network_verdict_is_refreshed_at_the_lowered_pace() {
    // The verdict is read on every check, so a lowered interval has to bring
    // it along: a route that goes away is noticed within the new pace, not at
    // the minute the engine started with.
    let route = FixedRoute::new(true);
    let engine = Engine::start(Config {
        routes: Arc::new(route.clone()),
        fetch_tick: Duration::from_secs(60),
        ..config(Duration::from_secs(60))
    });
    let h = engine.handle();
    // The engine checks once as it starts. Past that, the next check at the
    // old pace is a minute out.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let events = h.subscribe();
    h.set_fetch_interval(Duration::from_millis(200)).await.unwrap();
    route.set(false);

    let seen = network_changes(events, Duration::from_secs(3)).await;
    assert!(
        seen.iter().any(|n| n.is_down()),
        "the route going away was not noticed at the lowered interval: {seen:?}"
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn background_transcripts_are_bounded() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 2);
    let engine =
        Engine::start(Config { background_history: 3, ..config(Duration::from_millis(120)) });
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    tokio::time::sleep(Duration::from_secs(4)).await;
    let kept = h.background_jobs().await.unwrap();
    assert!(kept.len() <= 3, "kept {} background transcripts, bound is 3", kept.len());
    assert!(!kept.is_empty(), "the bound evicted everything");
    engine.shutdown().await;
}

/// Count the background fetches the engine starts over `window`.
async fn background_starts(h: &EngineHandle, window: Duration) -> usize {
    let mut events = h.subscribe();
    let mut started = 0;
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return started;
        }
        match tokio::time::timeout(left, events.recv()).await {
            Ok(Ok(Event::JobStateChanged {
                origin: JobOrigin::Background,
                state: JobState::Queued,
                ..
            })) => started += 1,
            Ok(Ok(_)) => continue,
            Ok(Err(_)) | Err(_) => return started,
        }
    }
}

/// Every `NetworkChanged` on `events` over `window`.
async fn network_changes(
    mut events: tokio::sync::broadcast::Receiver<Event>,
    window: Duration,
) -> Vec<Network> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return seen;
        }
        match tokio::time::timeout(left, events.recv()).await {
            Ok(Ok(Event::NetworkChanged(n))) => seen.push(n),
            Ok(Ok(_)) => continue,
            Ok(Err(_)) | Err(_) => return seen,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_network_stops_the_app_asking_again() {
    // Forty repositories cannot each discover the same closed lid. Once one
    // fetch has said the machine cannot get out, automatic fetching is held,
    // and a single repository is asked at the recheck interval.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 4);
    w.go_offline();
    let engine = Engine::start(Config {
        fetch: FetchPolicy {
            backoff: [Duration::from_millis(50); 4],
            // High enough that nothing stops fetching by being quarantined —
            // whatever holds it here has to be the outage.
            quarantine_after: 1000,
            recheck: Duration::from_secs(5),
            ..config(Duration::from_millis(100)).fetch
        },
        ..config(Duration::from_millis(100))
    });
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    let started = background_starts(&h, Duration::from_secs(3)).await;
    assert!(started <= 8, "{started} fetches in three seconds with no network");
    assert!(
        h.snapshot().await.unwrap().iter().any(|s| s.fetch.last_attempt.is_some()),
        "nothing was tried at all, so nothing could have learned the network was down"
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_network_never_quarantines_a_repository() {
    // Quarantine is for a repository that keeps refusing, and it is the user
    // who has to lift it — one per repository, by hand. Spending it on a
    // closed lid would silence a whole working set for a reason none of them
    // had any part in.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 4);
    w.go_offline();
    let engine = Engine::start(Config {
        fetch: FetchPolicy {
            backoff: [Duration::from_millis(50); 4],
            quarantine_after: 2,
            recheck: Duration::from_millis(200),
            ..config(Duration::from_millis(100)).fetch
        },
        ..config(Duration::from_millis(100))
    });
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    tokio::time::sleep(Duration::from_secs(3)).await;

    let snaps = h.snapshot().await.unwrap();
    let quarantined: Vec<&str> = snaps
        .iter()
        .filter(|s| matches!(s.fetch.schedule, FetchSchedule::Quarantined { .. }))
        .map(|s| s.id.name())
        .collect();
    assert!(quarantined.is_empty(), "the outage quarantined {quarantined:?}");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fetching_resumes_when_the_network_comes_back() {
    // Nothing tells the app the network returned, so it has to keep one
    // question open: the recheck is the whole reason the hold is not a stop.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 3);
    let was = w.go_offline();
    let engine = Engine::start(Config {
        fetch: FetchPolicy {
            // The one fetch that established the verdict counted, so that
            // repository is backing off like any other failure. Short, so the
            // test is not waiting out a minute of it.
            backoff: [Duration::from_millis(50); 4],
            recheck: Duration::from_millis(200),
            ..config(Duration::from_millis(100)).fetch
        },
        ..config(Duration::from_millis(100))
    });
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    assert!(
        wait_for(&h, Duration::from_secs(10), |snaps| {
            snaps.iter().filter(|s| s.fetch.last_attempt.is_some()).count() >= 2
        })
        .await,
        "the outage was never noticed"
    );

    w.come_back(&was);
    w.advance();

    assert!(
        wait_for(&h, Duration::from_secs(20), |snaps| {
            snaps.iter().all(|s| s.fetch.last_success.is_some())
        })
        .await,
        "fetching never resumed: {:#?}",
        h.snapshot().await.unwrap().iter().map(|s| s.fetch.clone()).collect::<Vec<_>>()
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_route_off_the_machine_nothing_is_even_spawned() {
    // The half a failed fetch cannot do: with no route there is nothing to
    // learn from trying, so nothing is tried, and no repository ends up with a
    // failure against its name for a fact about the machine.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 4);
    w.hosted_remotes();
    let route = FixedRoute::new(false);
    let engine = Engine::start(Config {
        routes: Arc::new(route.clone()),
        ..config(Duration::from_millis(100))
    });
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    let started = background_starts(&h, Duration::from_secs(2)).await;
    assert_eq!(started, 0, "{started} fetches were spawned with no route off the machine");

    let snaps = h.snapshot().await.unwrap();
    assert!(snaps.iter().all(|s| s.fetch.last_attempt.is_none()), "something was attempted anyway");
    assert!(h.network().await.unwrap().is_down(), "the verdict never noticed");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_refuses_once_rather_than_every_repository_failing() {
    // What the user sees before confirming: one reason, on every row that
    // needed a network, instead of forty transcripts of the same thing.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 3);
    w.hosted_remotes();
    let engine = Engine::start(Config {
        routes: Arc::new(FixedRoute::new(false)),
        fetch: FetchPolicy { enabled: false, ..config(Duration::from_secs(900)).fetch },
        ..config(Duration::from_secs(900))
    });
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    let plan = h.plan(Action::Fetch { prune: true, tags: false }, Selection::All).await.unwrap();
    assert!(plan.eligible.is_empty(), "a fetch was planned with no route");
    // Automatic fetching is off, and the verdict still has to agree with the
    // plan: it is what the user is shown as the reason.
    assert_eq!(h.network().await.unwrap().outage(), Some(Outage::NoRoute));
    assert_eq!(plan.skipped.len(), 3);
    assert!(
        plan.skipped.iter().all(|(_, why)| *why == SkipReason::NoNetwork),
        "{:?}",
        plan.skipped
    );

    // And local work is untouched: the gate is about remotes, not about mood.
    let local = h.plan(Action::Stash { include_untracked: false }, Selection::All).await.unwrap();
    assert!(
        !local.skipped.iter().any(|(_, why)| *why == SkipReason::NoNetwork),
        "a stash was refused for want of a network"
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_returning_route_starts_everything_again_without_a_fetch_to_prove_it() {
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 3);
    w.hosted_remotes();
    let route = FixedRoute::new(false);
    let engine = Engine::start(Config {
        routes: Arc::new(route.clone()),
        ..config(Duration::from_millis(100))
    });
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(h.network().await.unwrap().is_down());

    route.set(true);

    assert!(
        wait_for(&h, Duration::from_secs(10), |snaps| {
            snaps.iter().all(|s| s.fetch.last_success.is_some())
        })
        .await,
        "plugging the machine back in did not restart fetching"
    );
    assert!(!h.network().await.unwrap().is_down());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_on_this_disk_keeps_fetching_with_no_route_at_all() {
    // The gate is about remotes, not about mood. A clone from a path on this
    // machine is as reachable with the wifi off as with it on, and refusing it
    // would be refusing work that was never going to fail.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 2);
    let engine = Engine::start(Config {
        routes: Arc::new(FixedRoute::new(false)),
        ..config(Duration::from_millis(100))
    });
    let h = engine.handle();
    let changes = tokio::spawn(network_changes(h.subscribe(), Duration::from_secs(2)));
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();
    w.advance();

    assert!(
        wait_for(&h, Duration::from_secs(10), |snaps| {
            snaps.iter().all(|s| s.fetch.last_success.is_some())
        })
        .await,
        "a path remote was held for want of a network"
    );

    // And its successes say nothing about the network: the verdict went down
    // once and stayed there, rather than being lifted by every local fetch.
    // (The one change may land before the subscription does.)
    let changes = changes.await.unwrap();
    assert!(changes.len() <= 1, "the verdict flapped: {changes:?}");
    assert_eq!(h.network().await.unwrap().outage(), Some(Outage::NoRoute));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_on_this_disk_cannot_answer_for_the_network() {
    // A captive portal, and one repository cloned from a path. The path
    // fetches keep working, and none of them is allowed to lift the verdict —
    // which would send every hosted repository at the portal again.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 3);
    let was = w.go_offline();
    w.come_back(&was[..1]);
    let engine = Engine::start(Config {
        fetch: FetchPolicy {
            backoff: [Duration::from_millis(50); 4],
            quarantine_after: 1000,
            recheck: Duration::from_millis(200),
            ..config(Duration::from_millis(100)).fetch
        },
        ..config(Duration::from_millis(100))
    });
    let h = engine.handle();
    let changes = tokio::spawn(network_changes(h.subscribe(), Duration::from_secs(3)));
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    let changes = changes.await.unwrap();
    assert!(!changes.is_empty(), "the outage was never noticed");
    assert!(changes.iter().all(|n| n.is_down()), "a path remote lifted the verdict: {changes:?}");
    assert_eq!(h.network().await.unwrap().outage(), Some(Outage::Unreachable));
    engine.shutdown().await;
}

/// A probe that gives the answers it is handed, in order, one per probe.
///
/// What a probe reports about fetch health is only the starting point: the
/// engine carries its own across probes. So the first answer can stand in for
/// a history of failed fetches, and the rest show what survives a probe.
struct Scripted {
    answers: std::sync::Mutex<std::collections::VecDeque<RepoSnapshot>>,
}

impl Probe for Scripted {
    fn probe<'a>(&'a self, _req: ProbeRequest) -> BoxFuture<'a, RepoSnapshot> {
        let snap = self.answers.lock().unwrap().pop_front().expect("probed more than scripted");
        Box::pin(async move { snap })
    }

    fn refs<'a>(
        &'a self,
        _repos: Vec<RefRequest>,
        _query: RefQuery,
    ) -> BoxFuture<'a, Vec<Result<RefAnswer, RefError>>> {
        unreachable!("no plan is made here")
    }
}

/// Probe one repository with each of `answers` in turn — a scan, then a
/// refresh per answer after the first — and return what the engine kept.
async fn probed_in_turn(dir: &Path, answers: Vec<RepoSnapshot>) -> Vec<RepoSnapshot> {
    let root = dir.canonicalize().unwrap().join("repos");
    let path = root.join("a");
    std::fs::create_dir_all(path.join(".git")).unwrap();
    let answers: Vec<RepoSnapshot> = answers
        .into_iter()
        .map(|s| RepoSnapshot { id: RepoId::from_canonical(path.clone()), path: path.clone(), ..s })
        .collect();
    let rounds = answers.len();
    let probe = Arc::new(Scripted { answers: std::sync::Mutex::new(answers.into()) });
    // Nothing is fetched behind the test's back: what is left is what the
    // probes did to the schedule.
    let engine = Engine::with_probe(
        Config {
            fetch: FetchPolicy { enabled: false, ..FetchPolicy::default() },
            ..config(Duration::from_secs(900))
        },
        probe,
    );
    let h = engine.handle();
    let id = h.scan_to_completion(vec![root], false).await.unwrap().snapshots[0].id.clone();
    for _ in 1..rounds {
        let mut events = h.subscribe();
        h.refresh_repo(id.clone()).await.unwrap();
        while !matches!(events.recv().await.unwrap(), Event::ReposUpserted(_)) {}
    }
    let snaps = h.snapshot().await.unwrap();
    engine.shutdown().await;
    snaps
}

fn hosted(at: SystemTime) -> RepoSnapshot {
    let mut snap = RepoSnapshot::stub("/placeholder");
    snap.remotes =
        vec![Remote { name: "origin".into(), host: Some("git.example".into()), web: None }];
    snap.probed_at = at;
    snap.fetch = FetchHealth::due_now(at);
    snap
}

fn timed_out(at: SystemTime) -> RepoSnapshot {
    let id = RepoId::from_canonical(PathBuf::from("/placeholder"));
    RepoSnapshot::failed(id, RepoKind::Normal, at, ProbeOutcome::Timeout)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_probe_that_times_out_does_not_lift_a_quarantine() {
    // Quarantine is lifted by the user asking for a fetch, and by nothing
    // else. A slow `git status` is not the user asking.
    let tmp = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let succeeded = now - Duration::from_secs(86_400);
    let quarantined = FetchHealth {
        last_attempt: Some(now - Duration::from_secs(60)),
        last_success: Some(succeeded),
        schedule: FetchSchedule::Quarantined {
            since: now - Duration::from_secs(60),
            last_error: "fatal: repository not found".into(),
        },
    };
    let first = RepoSnapshot { fetch: quarantined.clone(), ..hosted(now) };

    let snaps = probed_in_turn(tmp.path(), vec![first, timed_out(now), hosted(now)]).await;

    assert_eq!(snaps[0].outcome, ProbeOutcome::Ok);
    assert_eq!(snaps[0].fetch, quarantined);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_probe_that_errors_does_not_reset_a_backoff() {
    let tmp = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let backing_off = FetchHealth {
        last_attempt: Some(now - Duration::from_secs(60)),
        last_success: None,
        schedule: FetchSchedule::BackingOff {
            until: now + Duration::from_secs(3_600),
            failures: 2,
        },
    };
    let first = RepoSnapshot { fetch: backing_off.clone(), ..hosted(now) };
    let errored = RepoSnapshot {
        outcome: ProbeOutcome::Error("fatal: index file corrupt".into()),
        ..timed_out(now)
    };

    let snaps = probed_in_turn(tmp.path(), vec![first, errored, hosted(now)]).await;

    assert_eq!(snaps[0].outcome, ProbeOutcome::Ok);
    assert_eq!(snaps[0].fetch, backing_off);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_successful_probe_that_finds_no_remotes_still_disables_fetching() {
    // The one probe whose word on fetch health is taken over the engine's:
    // with no remote there is nothing to back off from.
    let tmp = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let backing_off = FetchHealth {
        last_attempt: Some(now - Duration::from_secs(60)),
        last_success: None,
        schedule: FetchSchedule::BackingOff {
            until: now + Duration::from_secs(3_600),
            failures: 2,
        },
    };
    let first = RepoSnapshot { fetch: backing_off, ..hosted(now) };
    let mut remoteless = hosted(now);
    remoteless.remotes.clear();
    remoteless.fetch = FetchHealth::disabled();

    let snaps = probed_in_turn(tmp.path(), vec![first, remoteless]).await;

    assert_eq!(snaps[0].fetch, FetchHealth::disabled());
}

#[tokio::test(flavor = "multi_thread")]
async fn shutting_down_cancelling_kills_a_background_fetch_in_flight() {
    // A background fetch has no batch, so cancelling batches never reached
    // it: only the engine's own shutdown can.
    let tmp = tempfile::tempdir().unwrap();
    let w = world(tmp.path(), 1);
    let marker = w.dir.join("survived");
    // Stands in for the transport: ignores `SIGTERM`, a second at a time so
    // that only `SIGKILL` stops it, and says so if it lives five seconds.
    let script = w.dir.join("stubborn.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\ntrap '' TERM\nfor i in 1 2 3 4 5; do sleep 1; done\ntouch \"$1\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    for repo in w.paths() {
        let url = format!("ext::{} {}", script.display(), marker.display());
        git(&repo, &["remote", "set-url", "origin", &url]);
    }

    let engine = Engine::start(Config {
        routes: Arc::new(FixedRoute::new(true)),
        ..config(Duration::from_millis(200))
    });
    let h = engine.handle();
    let mut events = h.subscribe();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();
    let running = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(Event::JobStateChanged {
                origin: JobOrigin::Background,
                state: JobState::Running,
                ..
            }) = events.recv().await
            {
                return;
            }
        }
    })
    .await;
    assert!(running.is_ok(), "no background fetch started");

    let started = std::time::Instant::now();
    engine.cancel_and_shutdown().await;
    let took = started.elapsed();

    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(!marker.exists(), "a background fetch outlived the engine");
    assert!(took < Duration::from_secs(10), "stopping took {took:?}");
}
