//! A repository and its linked worktrees: a family sharing one git directory.

use git_scylla_core::{Action, Filter, JobOrigin, JobState, RepoSnapshot, SkipReason};
use git_scylla_engine::{Config, Engine, EngineHandle, Event, Plan, Policy, Selection};
use git_scylla_testkit::{git, hermetic_env};
use std::path::{Path, PathBuf};
use std::time::Duration;

// ---- fixtures ----------------------------------------------------------

/// A bare origin, a clone of it under `<dir>/repos/main`, and one linked
/// worktree per name in `worktrees`, each on its own new branch at
/// `<dir>/repos/<name>`. Returns the scan root.
fn family(dir: &Path, worktrees: &[&str]) -> PathBuf {
    let dir = dir.canonicalize().unwrap();
    git(&dir, &["init", "--bare", "-b", "main", "origin.git"]);
    let repos = dir.join("repos");
    std::fs::create_dir_all(&repos).unwrap();
    git(&repos, &["clone", dir.join("origin.git").to_str().unwrap(), "main"]);
    let main = repos.join("main");
    std::fs::write(main.join("a.txt"), "one\n").unwrap();
    git(&main, &["add", "a.txt"]);
    git(&main, &["commit", "-m", "c1"]);
    git(&main, &["push", "-u", "origin", "main"]);
    for wt in worktrees {
        git(&main, &["worktree", "add", &format!("../{wt}"), "-b", wt]);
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

async fn run(h: &EngineHandle, plan: Plan) -> Vec<git_scylla_core::Job> {
    let mut events = h.subscribe();
    let batch = h.start_batch(plan, JobOrigin::User).await.unwrap();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == batch) {}
    h.jobs(batch).await.unwrap()
}

fn by_name<'a>(snaps: &'a [RepoSnapshot], name: &str) -> &'a RepoSnapshot {
    snaps.iter().find(|s| s.id.name() == name).unwrap_or_else(|| {
        panic!("{name} is not a row: {:?}", snaps.iter().map(|s| s.id.name()).collect::<Vec<_>>())
    })
}

fn only(snaps: &[RepoSnapshot], names: &[&str]) -> Selection {
    Selection::Ids(names.iter().map(|n| by_name(snaps, n).id.clone()).collect())
}

// ---- the stash stack is shared -----------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_stash_count_shows_on_the_main_repository_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["wt"]);
    std::fs::write(root.join("main/a.txt"), "work\n").unwrap();
    git(&root.join("main"), &["stash"]);

    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;

    let main = by_name(&snaps, "main");
    let wt = by_name(&snaps, "wt");
    assert!(main.status_line().contains('\u{2691}'), "{}", main.status_line());
    assert!(
        !wt.status_line().contains('\u{2691}'),
        "the worktree claims the shared stack: {}",
        wt.status_line()
    );
    assert!(Filter::parse("stashes:>0").unwrap().matches(main));
    assert!(!Filter::parse("stashes:>0").unwrap().matches(wt));

    // Where a stash is applied is the user's choice, so pop stays available.
    let plan = h.plan(Action::StashPop, only(&snaps, &["wt"])).await.unwrap();
    assert_eq!(plan.eligible.len(), 1, "{:?}", plan.skipped);
    assert_eq!(plan.eligible[0].0.name(), "wt");
}

// ---- fetch runs once per family ----------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_fetches_each_family_once_from_its_main_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["a-wt", "z-wt"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;
    let main = by_name(&snaps, "main").id.clone();

    let plan = h.plan(Action::Fetch { prune: true, tags: false }, Selection::All).await.unwrap();
    let fetched: Vec<_> = plan.eligible.iter().map(|(id, _)| id.name()).collect();
    assert_eq!(fetched, vec!["main"], "skipped: {:?}", plan.skipped);
    assert_eq!(plan.skipped.len(), 2, "{:?}", plan.skipped);
    for (_, why) in &plan.skipped {
        assert_eq!(*why, SkipReason::FetchedWithFamily(main.clone()));
    }

    let jobs = run(&h, plan).await;
    let ran: Vec<_> =
        jobs.iter().filter(|j| !matches!(j.state, JobState::Skipped { .. })).collect();
    assert_eq!(ran.len(), 1, "{jobs:?}");
    assert_eq!(ran[0].state, JobState::Ok, "{:?}", ran[0].log);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_main_checkout_the_first_member_by_path_fetches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["a-wt", "z-wt"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;

    let plan = h
        .plan(Action::Fetch { prune: true, tags: false }, only(&snaps, &["z-wt", "a-wt"]))
        .await
        .unwrap();
    let fetched: Vec<_> = plan.eligible.iter().map(|(id, _)| id.name()).collect();
    assert_eq!(fetched, vec!["a-wt"]);
    assert_eq!(
        plan.skipped,
        vec![(
            by_name(&snaps, "z-wt").id.clone(),
            SkipReason::FetchedWithFamily(by_name(&snaps, "a-wt").id.clone())
        )]
    );
    let jobs = run(&h, plan).await;
    assert!(jobs.iter().any(|j| j.state == JobState::Ok), "{jobs:?}");

    // The family shares one schedule: the fetch was every member's.
    let after = h.snapshot().await.unwrap();
    let health = |n: &str| by_name(&after, n).fetch.clone();
    assert!(health("a-wt").last_success.is_some());
    assert_eq!(health("main"), health("a-wt"));
    assert_eq!(health("z-wt"), health("a-wt"));
}

// ---- a job refreshes its whole family ----------------------------------

/// Poll the engine's rows until `ok` holds, or fail after a few seconds.
async fn eventually(
    h: &EngineHandle,
    what: &str,
    ok: impl Fn(&[RepoSnapshot]) -> bool,
) -> Vec<RepoSnapshot> {
    for _ in 0..100 {
        let snaps = h.snapshot().await.unwrap();
        if ok(&snaps) {
            return snaps;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never true: {what}: {:#?}", h.snapshot().await.unwrap());
}

/// Push a commit to the family's origin from a separate clone.
fn advance_origin(dir: &Path) {
    let dir = dir.canonicalize().unwrap();
    git(&dir, &["clone", dir.join("origin.git").to_str().unwrap(), "elsewhere"]);
    let other = dir.join("elsewhere");
    std::fs::write(other.join("a.txt"), "two\n").unwrap();
    git(&other, &["commit", "-am", "c2"]);
    git(&other, &["push", "origin", "main"]);
}

fn behind(s: &RepoSnapshot) -> Option<u32> {
    s.upstream.as_ref().and_then(|u| u.behind())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_in_a_worktree_refreshes_the_main_repository_row() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["wt"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;
    assert_eq!(behind(by_name(&snaps, "main")), Some(0));
    advance_origin(tmp.path());

    let plan =
        h.plan(Action::Fetch { prune: true, tags: false }, only(&snaps, &["wt"])).await.unwrap();
    let jobs = run(&h, plan).await;
    assert_eq!(jobs[0].state, JobState::Ok, "{:?}", jobs[0].log);

    eventually(&h, "main is one behind", |s| behind(by_name(s, "main")) == Some(1)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_outside_a_family_re_probes_only_its_own_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["wt"]);
    git(&root, &["init", "-b", "main", "loner"]);
    std::fs::write(root.join("loner/b.txt"), "b\n").unwrap();
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;
    let before = |n: &str| by_name(&snaps, n).probed_at;

    let commit = Action::Commit { message: "m".into(), stage_all: true, no_verify: false };
    let jobs = run(&h, h.plan(commit, only(&snaps, &["loner"])).await.unwrap()).await;
    assert_eq!(jobs[0].state, JobState::Ok, "{:?}", jobs[0].log);

    eventually(&h, "loner re-probed", |s| by_name(s, "loner").probed_at > before("loner")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = h.snapshot().await.unwrap();
    assert_eq!(by_name(&after, "main").probed_at, before("main"));
    assert_eq!(by_name(&after, "wt").probed_at, before("wt"));
}

// ---- a branch checked out in another worktree --------------------------

fn to_default() -> Action {
    Action::CheckoutDefault { branch: None, only_if_upstream_gone: false }
}

fn sync() -> Action {
    Action::SyncDefault { mode: git_scylla_core::PullMode::FfOnly, plan: None }
}

fn skip_of(plan: &Plan, snaps: &[RepoSnapshot], name: &str) -> Option<SkipReason> {
    let id = &by_name(snaps, name).id;
    plan.skipped.iter().find(|(s, _)| s == id).map(|(_, why)| why.clone())
}

fn eligible(plan: &Plan) -> Vec<&str> {
    plan.eligible.iter().map(|(id, _)| id.name()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_a_sibling_has_checked_out_is_skipped_up_front() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["wt"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;
    let held_by = |branch: &str, name: &str| SkipReason::CheckedOutElsewhere {
        branch: branch.into(),
        worktree: by_name(&snaps, name).id.clone(),
    };

    let checkout = Action::Checkout { rev: "wt".into(), create: false };
    let plan = h.plan(checkout, only(&snaps, &["main"])).await.unwrap();
    assert_eq!(eligible(&plan), Vec::<&str>::new());
    assert_eq!(skip_of(&plan, &snaps, "main"), Some(held_by("wt", "wt")));

    for action in [to_default(), sync()] {
        let plan = h.plan(action.clone(), only(&snaps, &["wt"])).await.unwrap();
        assert_eq!(eligible(&plan), Vec::<&str>::new(), "{action}");
        assert_eq!(skip_of(&plan, &snaps, "wt"), Some(held_by("main", "main")), "{action}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn of_two_members_wanting_the_trunk_the_main_checkout_gets_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["a-wt", "z-wt"]);
    git(&root.join("main"), &["checkout", "-b", "elsewhere"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;
    let held_by = |name: &str| SkipReason::CheckedOutElsewhere {
        branch: "main".into(),
        worktree: by_name(&snaps, name).id.clone(),
    };

    let plan = h.plan(to_default(), Selection::All).await.unwrap();
    assert_eq!(eligible(&plan), vec!["main"]);
    assert_eq!(skip_of(&plan, &snaps, "a-wt"), Some(held_by("main")));
    assert_eq!(skip_of(&plan, &snaps, "z-wt"), Some(held_by("main")));

    let plan = h.plan(to_default(), only(&snaps, &["z-wt", "a-wt"])).await.unwrap();
    assert_eq!(eligible(&plan), vec!["a-wt"]);
    assert_eq!(skip_of(&plan, &snaps, "z-wt"), Some(held_by("a-wt")));

    let jobs = run(&h, h.plan(to_default(), Selection::All).await.unwrap()).await;
    assert!(jobs.iter().all(|j| !matches!(j.state, JobState::Failed { .. })), "{jobs:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_main_repositorys_head_holds_no_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    git(&dir, &["init", "-b", "main", "seed"]);
    git(&dir.join("seed"), &["commit", "--allow-empty", "-m", "c1"]);
    let repos = dir.join("repos");
    std::fs::create_dir_all(&repos).unwrap();
    git(&repos, &["clone", "--bare", dir.join("seed").to_str().unwrap(), "foo.git"]);
    git(&repos.join("foo.git"), &["worktree", "add", "../wt", "-b", "wt"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![repos], false).await.unwrap().snapshots;
    assert_eq!(by_name(&snaps, "foo.git").branch(), Some("main"));

    let checkout = Action::Checkout { rev: "main".into(), create: false };
    let plan = h.plan(checkout, only(&snaps, &["wt"])).await.unwrap();
    assert_eq!(eligible(&plan), vec!["wt"], "{:?}", plan.skipped);
    let jobs = run(&h, plan).await;
    assert!(jobs.iter().all(|j| j.state == JobState::Ok), "{jobs:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_undo_does_not_check_out_a_branch_a_sibling_took_since() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["wt"]);
    let main = root.join("main");
    git(&main, &["branch", "side"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;

    let checkout = Action::Checkout { rev: "side".into(), create: false };
    let mut events = h.subscribe();
    let batch = h
        .start_batch(h.plan(checkout, only(&snaps, &["main"])).await.unwrap(), JobOrigin::User)
        .await
        .unwrap();
    while !matches!(events.recv().await, Ok(Event::BatchDone { id, .. }) if id == batch) {}
    // The worktree takes the branch the undo would go back to.
    git(&root.join("wt"), &["checkout", "main"]);
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;

    let undo = h.plan_undo(batch).await.unwrap();
    assert_eq!(eligible(&undo), Vec::<&str>::new());
    assert_eq!(
        skip_of(&undo, &snaps, "main"),
        Some(SkipReason::CheckedOutElsewhere {
            branch: "main".into(),
            worktree: by_name(&snaps, "wt").id.clone(),
        })
    );
}

// ---- dev tag runs once per family --------------------------------------

fn dev_tag() -> Action {
    Action::DevTag {
        channel: "dev".into(),
        bump: git_scylla_core::version::Bump::Minor,
        name: None,
        push: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_family_is_dev_tagged_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["a-wt", "z-wt"]);
    let other = tmp.path().canonicalize().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-b", "main", "solo"]);
    git(&other.join("solo"), &["commit", "--allow-empty", "-m", "c1"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone(), other], false).await.unwrap().snapshots;
    let tagged_with = |name: &str| SkipReason::TaggedWithFamily(by_name(&snaps, name).id.clone());

    let plan = h.plan(dev_tag(), Selection::All).await.unwrap();
    assert_eq!(eligible(&plan), vec!["solo", "main"], "{:?}", plan.skipped);
    assert_eq!(skip_of(&plan, &snaps, "a-wt"), Some(tagged_with("main")));
    assert_eq!(skip_of(&plan, &snaps, "z-wt"), Some(tagged_with("main")));

    let plan = h.plan(dev_tag(), only(&snaps, &["z-wt", "a-wt"])).await.unwrap();
    assert_eq!(eligible(&plan), vec!["a-wt"]);
    assert_eq!(skip_of(&plan, &snaps, "z-wt"), Some(tagged_with("a-wt")));

    let jobs = run(&h, h.plan(dev_tag(), Selection::All).await.unwrap()).await;
    assert!(jobs.iter().all(|j| !matches!(j.state, JobState::Failed { .. })), "{jobs:?}");
}

// ---- the watcher credits a worktree's changes to its row ----------------

/// A real watcher on `root`, indexed from the engine and forwarding to it, as
/// the desktop app wires one.
async fn watching(h: &EngineHandle, root: &Path) -> git_scylla_watch::Watcher {
    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
    let watcher =
        git_scylla_watch::Watcher::start(&[root.to_path_buf()], tx, Duration::from_millis(100))
            .unwrap();
    let covered = watcher.reindex(h.watched().await.unwrap());
    h.set_watched(covered).await.unwrap();
    let forward = h.clone();
    tokio::spawn(async move {
        while let Some(what) = rx.recv().await {
            if forward.invalidate(what).await.is_err() {
                return;
            }
        }
    });
    // FSEvents reports from the moment it starts; let it settle first.
    tokio::time::sleep(Duration::from_millis(300)).await;
    watcher
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_in_a_worktree_refreshes_the_worktrees_row() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["wt"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;
    let _watcher = watching(&h, &root).await;
    let before = by_name(&snaps, "wt").head_oid.clone();

    git(&root.join("wt"), &["commit", "--allow-empty", "-m", "in the worktree"]);

    eventually(&h, "the worktree's row moved", |s| by_name(s, "wt").head_oid != before).await;
    let after = h.snapshot().await.unwrap();
    assert!(by_name(&after, "main").is_clean());
    assert_eq!(by_name(&after, "main").head_oid, by_name(&snaps, "main").head_oid);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_shared_refs_refreshes_every_member() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["wt"]);
    git(&root.join("wt"), &["branch", "--set-upstream-to=origin/main"]);
    let h = Engine::start(config()).handle();
    h.scan_to_completion(vec![root.clone()], false).await.unwrap();
    let _watcher = watching(&h, &root).await;
    advance_origin(tmp.path());

    // A fetch from a terminal, in the main checkout.
    git(&root.join("main"), &["fetch"]);

    eventually(&h, "both rows are one behind", |s| {
        behind(by_name(s, "main")) == Some(1) && behind(by_name(s, "wt")) == Some(1)
    })
    .await;
}

// ---- the watcher adds and removes worktree rows ------------------------

fn names(snaps: &[RepoSnapshot]) -> Vec<String> {
    let mut n: Vec<String> = snaps.iter().map(|s| s.id.name().to_string()).collect();
    n.sort();
    n
}

#[tokio::test(flavor = "multi_thread")]
async fn adding_a_worktree_adds_its_row_without_a_rescan() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &[]);
    let outside = tmp.path().canonicalize().unwrap().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let h = Engine::start(config()).handle();
    h.scan_to_completion(vec![root.clone()], false).await.unwrap();
    let _watcher = watching(&h, &root).await;

    let main = root.join("main");
    git(&main, &["worktree", "add", ".claude/worktrees/inside", "-b", "inside"]);
    git(&main, &["worktree", "add", outside.join("far").to_str().unwrap(), "-b", "far"]);

    let snaps =
        eventually(&h, "both new worktrees are rows", |s| names(s) == ["far", "inside", "main"])
            .await;
    let main_id = by_name(&snaps, "main").id.clone();
    for wt in ["far", "inside"] {
        assert_eq!(
            by_name(&snaps, wt).kind,
            git_scylla_core::RepoKind::Worktree { main: main_id.clone() }
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_or_pruning_a_worktree_removes_its_row() {
    let tmp = tempfile::tempdir().unwrap();
    let root = family(tmp.path(), &["near"]);
    let outside = tmp.path().canonicalize().unwrap().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let main = root.join("main");
    git(&main, &["worktree", "add", outside.join("far").to_str().unwrap(), "-b", "far"]);
    let h = Engine::start(config()).handle();
    let snaps = h.scan_to_completion(vec![root.clone()], false).await.unwrap().snapshots;
    assert_eq!(names(&snaps), ["far", "main", "near"]);
    let _watcher = watching(&h, &root).await;
    let mut events = h.subscribe();

    git(&main, &["worktree", "remove", "../near"]);
    eventually(&h, "near is gone", |s| names(s) == ["far", "main"]).await;
    let mut announced = Vec::new();
    while let Ok(e) = events.try_recv() {
        if let Event::ReposRemoved(ids) = e {
            announced.extend(ids.into_iter().map(|id| id.name().to_string()));
        }
    }
    assert_eq!(announced, ["near"]);

    // Deleted by hand where no watcher sees, then pruned.
    std::fs::remove_dir_all(outside.join("far")).unwrap();
    git(&main, &["worktree", "prune"]);
    eventually(&h, "far is gone", |s| names(s) == ["main"]).await;
}
