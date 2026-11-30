//! Classifying a `.git` file made by real `git`: a linked worktree or a
//! submodule, whatever the directories above its owner are called.

use git_scylla_core::{RepoId, RepoKind};
use git_scylla_discovery::{WalkOptions, Walker};
use git_scylla_testkit::git;
use std::fs;
use std::path::{Path, PathBuf};

fn kind_of(root: &Path, repo: &Path) -> RepoKind {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let errors = Walker::new(vec![root.to_path_buf()])
        .options(WalkOptions { nested: true, max_depth: None })
        .walk(tx)
        .errors;
    assert!(errors.is_empty(), "{errors:?}");
    while let Ok(f) = rx.try_recv() {
        if f.path == repo {
            return f.kind;
        }
    }
    panic!("{} was not discovered", repo.display());
}

fn repo_with_commit(at: &Path) -> PathBuf {
    fs::create_dir_all(at).unwrap();
    git(at, &["init", "-q"]);
    fs::write(at.join("a.txt"), "a\n").unwrap();
    git(at, &["add", "a.txt"]);
    git(at, &["commit", "-q", "-m", "c1"]);
    at.to_path_buf()
}

#[test]
fn a_submodule_of_a_repository_under_a_worktrees_directory_is_a_submodule() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp = tmp.path().canonicalize().unwrap();
    let origin = repo_with_commit(&tmp.join("origins/sub"));
    let root = tmp.join("worktrees");
    let sup = repo_with_commit(&root.join("super"));
    git(&sup, &["submodule", "add", "-q", origin.to_str().unwrap(), "sub"]);

    assert_eq!(
        kind_of(&root, &sup.join("sub")),
        RepoKind::Submodule { parent: RepoId::new(&sup).unwrap() }
    );
}

#[test]
fn a_linked_worktree_of_a_repository_under_a_modules_directory_is_a_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("modules");
    let main = repo_with_commit(&root.join("main"));
    git(&main, &["worktree", "add", "-q", "../linked", "-b", "wt"]);

    assert_eq!(
        kind_of(&root, &root.join("linked")),
        RepoKind::Worktree { main: RepoId::new(&main).unwrap() }
    );
}
