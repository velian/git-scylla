//! A repository and its linked worktrees: a family sharing one git directory.

use git_scylla_core::{Action, Filter, JobOrigin, RepoSnapshot};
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
