//! Linked worktrees, found through their main repository's worktree list as
//! well as by the walk.

use git_scylla_core::{RepoId, RepoKind};
use git_scylla_discovery::{RepoFound, WalkOptions, Walker};
use git_scylla_testkit::git;
use std::fs;
use std::path::{Path, PathBuf};

fn scan(roots: &[&Path], nested: bool) -> Vec<RepoFound> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let walked = Walker::new(roots.iter().map(|r| r.to_path_buf()))
        .options(WalkOptions { nested, max_depth: None })
        .walk(tx);
    assert!(walked.errors.is_empty(), "{:?}", walked.errors);
    let mut out = Vec::new();
    while let Ok(f) = rx.try_recv() {
        out.push(f);
    }
    assert_eq!(walked.found, out.len(), "the count matches what was sent");
    out
}

fn kind_of(found: &[RepoFound], path: &Path) -> RepoKind {
    let hits: Vec<_> = found.iter().filter(|f| f.path == path).collect();
    assert_eq!(hits.len(), 1, "{} found {} times in {found:#?}", path.display(), hits.len());
    hits[0].kind.clone()
}

fn repo_with_commit(at: &Path) -> PathBuf {
    fs::create_dir_all(at).unwrap();
    git(at, &["init", "-q", "-b", "main"]);
    fs::write(at.join("a.txt"), "a\n").unwrap();
    git(at, &["add", "a.txt"]);
    git(at, &["commit", "-q", "-m", "c1"]);
    at.canonicalize().unwrap()
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().canonicalize().unwrap();
    (t, p)
}

#[test]
fn a_worktree_inside_its_main_checkout_is_found_without_nested() {
    let (_t, root) = tmp();
    let main = repo_with_commit(&root.join("main"));
    git(&main, &["worktree", "add", "-q", ".claude/worktrees/x", "-b", "x"]);

    let found = scan(&[&root], false);
    assert_eq!(
        kind_of(&found, &main.join(".claude/worktrees/x")),
        RepoKind::Worktree { main: RepoId::new(&main).unwrap() }
    );
    assert_eq!(kind_of(&found, &main), RepoKind::Normal);
    assert_eq!(found.len(), 2);
}

#[test]
fn a_worktree_outside_every_scan_root_is_found_through_its_main_repository() {
    let (_t, tmp) = tmp();
    let root = tmp.join("scanned");
    let main = repo_with_commit(&root.join("main"));
    let elsewhere = tmp.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    git(&main, &["worktree", "add", "-q", elsewhere.join("wt").to_str().unwrap(), "-b", "wt"]);

    let found = scan(&[&root], false);
    assert_eq!(
        kind_of(&found, &elsewhere.join("wt")),
        RepoKind::Worktree { main: RepoId::new(&main).unwrap() }
    );
}

#[test]
fn a_listed_worktree_whose_folder_is_gone_is_skipped() {
    let (_t, root) = tmp();
    let main = repo_with_commit(&root.join("main"));
    git(&main, &["worktree", "add", "-q", "../gone", "-b", "gone"]);
    fs::remove_dir_all(root.join("gone")).unwrap();

    let found = scan(&[&root], false);
    assert_eq!(found.iter().map(|f| f.path.clone()).collect::<Vec<_>>(), vec![main]);
}

#[test]
fn a_worktree_reached_by_the_walk_and_the_list_appears_once() {
    let (_t, root) = tmp();
    let main = repo_with_commit(&root.join("main"));
    // Sorted before and after the main repository, so the walk reaches one
    // before the list does and the other after.
    git(&main, &["worktree", "add", "-q", "../a-before", "-b", "a"]);
    git(&main, &["worktree", "add", "-q", "../z-after", "-b", "z"]);
    git(&main, &["worktree", "add", "-q", "inside", "-b", "i"]);

    for nested in [false, true] {
        let found = scan(&[&root], nested);
        for wt in ["a-before", "z-after", "main/inside"] {
            assert_eq!(
                kind_of(&found, &root.join(wt)),
                RepoKind::Worktree { main: RepoId::new(&main).unwrap() },
                "nested={nested}"
            );
        }
        assert_eq!(found.len(), 4, "nested={nested}: {found:#?}");
    }
}

#[test]
fn a_worktree_of_a_bare_repository_belongs_to_it() {
    let (_t, root) = tmp();
    let seed = repo_with_commit(&root.join("seed"));
    git(&root, &["clone", "-q", "--bare", seed.to_str().unwrap(), "foo.git"]);
    let bare = root.join("foo.git");
    git(&bare, &["worktree", "add", "-q", "../wt", "-b", "wt"]);

    let found = scan(&[&root], false);
    assert_eq!(kind_of(&found, &bare), RepoKind::Bare);
    assert_eq!(
        kind_of(&found, &root.join("wt")),
        RepoKind::Worktree { main: RepoId::new(&bare).unwrap() }
    );
}

#[test]
fn a_worktree_whose_main_repository_is_not_scanned_is_still_a_worktree() {
    let (_t, tmp) = tmp();
    let main = repo_with_commit(&tmp.join("unscanned/main"));
    let root = tmp.join("scanned");
    fs::create_dir_all(&root).unwrap();
    git(&main, &["worktree", "add", "-q", root.join("wt").to_str().unwrap(), "-b", "wt"]);

    let found = scan(&[&root], false);
    assert_eq!(found.len(), 1);
    assert_eq!(
        kind_of(&found, &root.join("wt")),
        RepoKind::Worktree { main: RepoId::new(&main).unwrap() }
    );
}

#[test]
fn a_submodule_is_not_mistaken_for_a_listed_worktree() {
    let (_t, tmp) = tmp();
    let origin = repo_with_commit(&tmp.join("origins/sub"));
    let root = tmp.join("scanned");
    let sup = repo_with_commit(&root.join("super"));
    git(
        &sup,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            origin.to_str().unwrap(),
            "sub",
        ],
    );
    git(&sup, &["worktree", "add", "-q", "../wt", "-b", "wt"]);

    let found = scan(&[&root], false);
    assert_eq!(found.len(), 2, "{found:#?}");
    let found = scan(&[&root], true);
    assert_eq!(
        kind_of(&found, &sup.join("sub")),
        RepoKind::Submodule { parent: RepoId::new(&sup).unwrap() }
    );
    assert_eq!(found.len(), 3, "{found:#?}");
}
