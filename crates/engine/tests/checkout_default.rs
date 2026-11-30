//! Switching every repository to its own default branch, and leaving branches
//! that were deleted on the remote.

use git_scylla_core::{Action, BatchId, JobOrigin, JobState, SkipReason};
use git_scylla_engine::{Config, Engine, EngineHandle, Event, FixedRoute, Plan, Policy, Selection};
use git_scylla_testkit::Git;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const TO_DEFAULT: Action = Action::CheckoutDefault { branch: None, only_if_upstream_gone: false };
const LEAVE_GONE: Action = Action::CheckoutDefault { branch: None, only_if_upstream_gone: true };

struct World {
    git: Git,
    dir: PathBuf,
    repos: PathBuf,
}

impl World {
    fn new(tmp: &Path) -> Self {
        let dir = tmp.canonicalize().unwrap();
        let repos = dir.join("repos");
        std::fs::create_dir_all(&repos).unwrap();
        Self { git: Git::new(&dir), dir, repos }
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        self.git.run(cwd, args).unwrap_or_else(|e| panic!("{e}"))
    }

    /// A remote whose trunk is `trunk`, seeded with one commit, plus `extra`
    /// branches pushed alongside it.
    fn origin(&self, name: &str, trunk: &str, extra: &[&str]) -> PathBuf {
        let origin = self.dir.join(format!("{name}.git"));
        self.git(&self.dir, &["init", "--bare", "-b", trunk, origin.to_str().unwrap()]);
        let seed = self.dir.join(format!("{name}-seed"));
        self.git(&self.dir, &["clone", origin.to_str().unwrap(), seed.to_str().unwrap()]);
        self.git(&seed, &["checkout", "-b", trunk]);
        std::fs::write(seed.join("a.txt"), "one\n").unwrap();
        self.git(&seed, &["add", "a.txt"]);
        self.git(&seed, &["commit", "-m", "c1"]);
        self.git(&seed, &["push", "origin", trunk]);
        for branch in extra {
            self.git(&seed, &["push", "origin", &format!("{trunk}:refs/heads/{branch}")]);
        }
        origin
    }

    fn clone(&self, origin: &Path, name: &str) -> PathBuf {
        self.git(&self.repos, &["clone", origin.to_str().unwrap(), name]);
        self.repos.join(name)
    }

    fn on(&self, repo: &Path) -> String {
        self.git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
    }
}

fn config(route: bool) -> Config {
    Config {
        extra_env: vec![
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
            ("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()),
            ("GIT_AUTHOR_NAME".into(), "F".into()),
            ("GIT_AUTHOR_EMAIL".into(), "f@example.invalid".into()),
            ("GIT_COMMITTER_NAME".into(), "F".into()),
            ("GIT_COMMITTER_EMAIL".into(), "f@example.invalid".into()),
        ],
        probe_timeout: Duration::from_secs(20),
        policy: Policy { max_snapshot_age: Duration::from_secs(86_400), ..Default::default() },
        routes: Arc::new(FixedRoute::new(route)),
        ..Default::default()
    }
}

async fn run(h: &EngineHandle, plan: Plan) -> BatchId {
    let mut events = h.subscribe();
    let batch = h.start_batch(plan, JobOrigin::User).await.unwrap();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == batch) {}
    let jobs = h.jobs(batch).await.unwrap();
    assert!(jobs.iter().any(|j| j.state == JobState::Ok), "{jobs:#?}");
    assert!(
        jobs.iter().all(|j| matches!(j.state, JobState::Ok | JobState::Skipped { .. })),
        "{jobs:#?}"
    );
    batch
}

/// Long enough for the post-job re-probe to land, so undo judges fresh heads.
async fn settle(h: &EngineHandle) {
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let _ = h.snapshot().await;
}

fn reasons(plan: &Plan) -> Vec<(String, SkipReason)> {
    let mut out: Vec<_> =
        plan.skipped.iter().map(|(id, why)| (id.name().to_string(), why.clone())).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn every_repository_lands_on_its_own_default_branch_and_undo_puts_it_back() {
    let tmp = tempfile::tempdir().unwrap();
    let w = World::new(tmp.path());

    let on_main = w.clone(&w.origin("a", "main", &[]), "a");
    let on_master = w.clone(&w.origin("b", "master", &[]), "b");
    // The trunk exists here only as `origin/trunk`: git creates the local
    // branch from it, as `git checkout trunk` would by hand.
    let remote_only = w.clone(&w.origin("c", "trunk", &[]), "c");
    let already = w.clone(&w.origin("d", "main", &[]), "d");
    for repo in [&on_main, &on_master, &remote_only] {
        w.git(repo, &["checkout", "-b", "feature"]);
    }
    w.git(&remote_only, &["branch", "-D", "trunk"]);

    // No route off the machine: nothing here may ask for one. (These remotes
    // are paths, so the plan-time refusal is covered by the plan unit tests.)
    let engine = Engine::start(config(false));
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    let plan = h.plan(TO_DEFAULT, Selection::All).await.unwrap();
    assert_eq!(reasons(&plan), [("d".to_string(), SkipReason::UpToDate)]);
    let mut commands: Vec<String> = plan.view().variants.into_iter().map(|v| v.command).collect();
    commands.sort();
    assert_eq!(commands, ["git checkout main", "git checkout master", "git checkout trunk"]);

    let batch = run(&h, plan).await;
    assert_eq!(w.on(&on_main), "main");
    assert_eq!(w.on(&on_master), "master");
    assert_eq!(w.on(&remote_only), "trunk");
    assert_eq!(w.git(&remote_only, &["rev-parse", "--abbrev-ref", "trunk@{u}"]), "origin/trunk");
    assert_eq!(w.on(&already), "main");

    settle(&h).await;
    let undo = h.plan_undo(batch).await.unwrap();
    assert_eq!(undo.eligible.len(), 3, "{:?}", reasons(&undo));
    let mut events = h.subscribe();
    let back = h.start_undo(batch, undo).await.unwrap();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == back) {}
    for repo in [&on_main, &on_master, &remote_only] {
        assert_eq!(w.on(repo), "feature", "{}", repo.display());
    }

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_branches_deleted_on_the_remote_are_left_and_they_are_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let w = World::new(tmp.path());
    let origin = w.origin("o", "main", &["merged", "live"]);

    let stranded = w.clone(&origin, "stranded");
    w.git(&stranded, &["checkout", "merged"]);
    let live = w.clone(&origin, "live");
    w.git(&live, &["checkout", "live"]);
    let untracked = w.clone(&origin, "untracked");
    w.git(&untracked, &["checkout", "-b", "local-only"]);

    // Merged and deleted on the remote; a pruning fetch is what records it.
    w.git(&w.dir.join("o-seed"), &["push", "origin", "--delete", "merged"]);
    w.git(&stranded, &["fetch", "--prune"]);

    let engine = Engine::start(config(true));
    let h = engine.handle();
    h.scan_to_completion(vec![w.repos.clone()], false).await.unwrap();

    let plan = h.plan(LEAVE_GONE, Selection::All).await.unwrap();
    assert_eq!(
        reasons(&plan),
        [
            ("live".to_string(), SkipReason::UpstreamExists),
            ("untracked".to_string(), SkipReason::NoUpstream),
        ]
    );
    assert_eq!(plan.eligible.len(), 1);
    assert!(plan.warning.as_deref().is_some_and(|w| w.contains("kept")), "{:?}", plan.warning);

    let batch = run(&h, plan).await;
    assert_eq!(w.on(&stranded), "main");
    assert_eq!(
        w.git(&stranded, &["branch", "--list", "merged"]),
        "merged",
        "the branch was deleted"
    );
    assert_eq!(w.on(&live), "live");
    assert_eq!(w.on(&untracked), "local-only");

    settle(&h).await;
    let undo = h.plan_undo(batch).await.unwrap();
    assert_eq!(undo.eligible.len(), 1, "{:?}", reasons(&undo));
    let mut events = h.subscribe();
    let back = h.start_undo(batch, undo).await.unwrap();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == back) {}
    assert_eq!(w.on(&stranded), "merged");

    engine.shutdown().await;
}
