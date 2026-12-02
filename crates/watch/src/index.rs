//! Which repository does a changed path belong to?
//!
//! Two prefix questions: is any ancestor of this path a repository's working
//! tree, and is any ancestor a git directory. The second matters because a
//! linked worktree keeps its git directory inside its main repository's, so
//! a change there belongs to the worktree, or to the whole family, rather than
//! to whichever working tree the path happens to sit in. Both are answered
//! with a sorted `Vec` and binary search.

use git_scylla_core::RepoId;
use std::path::{Path, PathBuf};

/// One repository the watcher can attribute a path to.
///
/// Carries its git directories so that nothing has to be read from disk per
/// event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watched {
    pub id: RepoId,
    /// The worktree root, or the repository itself when bare.
    pub path: PathBuf,
    /// This repository's own git directory: `<path>/.git`, the root itself
    /// when bare, or `<main git dir>/worktrees/<id>` for a linked worktree.
    /// Its `HEAD`, index and operation state live here.
    pub git_dir: PathBuf,
    /// The git directory the family shares: refs, config, stash, objects. The
    /// same as `git_dir` except for a linked worktree.
    pub common_dir: PathBuf,
}

impl Watched {
    /// A repository whose git directory is `<path>/.git`.
    pub fn checkout(id: RepoId, path: PathBuf) -> Self {
        let git_dir = path.join(".git");
        Self { id, common_dir: git_dir.clone(), git_dir, path }
    }

    /// A bare repository: its root is its git directory.
    pub fn bare(id: RepoId, path: PathBuf) -> Self {
        Self { id, git_dir: path.clone(), common_dir: path.clone(), path }
    }

    /// A linked worktree, whose git directory is `<common>/worktrees/<id>`.
    pub fn linked(id: RepoId, path: PathBuf, git_dir: PathBuf) -> Self {
        let common_dir = git_dir.parent().and_then(Path::parent).map_or_else(
            // Not under a `worktrees` directory: nothing to share with.
            || git_dir.clone(),
            Path::to_path_buf,
        );
        Self { id, path, git_dir, common_dir }
    }

    /// Is the root itself the git directory?
    pub fn is_bare(&self) -> bool {
        self.git_dir == self.path
    }

    /// Is this a linked worktree, keeping its git directory in another's?
    pub fn is_linked(&self) -> bool {
        self.git_dir != self.common_dir
    }
}

/// Path → repository, by longest prefix.
#[derive(Debug, Clone, Default)]
pub struct Index {
    /// Sorted by path. Rebuilt on each scan, never mutated in place.
    entries: Vec<Watched>,
    /// Every git directory an entry names, own or shared, sorted and unique.
    git_dirs: Vec<PathBuf>,
}

impl Index {
    pub fn new(repos: impl IntoIterator<Item = Watched>) -> Self {
        let mut entries: Vec<Watched> = repos.into_iter().collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        entries.dedup_by(|a, b| a.path == b.path);
        let mut git_dirs: Vec<PathBuf> =
            entries.iter().flat_map(|e| [e.git_dir.clone(), e.common_dir.clone()]).collect();
        git_dirs.sort();
        git_dirs.dedup();
        Self { entries, git_dirs }
    }

    /// The innermost git directory, own or shared, that `path` is in.
    pub fn git_dir_of(&self, path: &Path) -> Option<&Path> {
        let at = self.git_dirs.partition_point(|d| d.as_path() <= path);
        self.git_dirs[..at].iter().rev().find(|d| path.starts_with(d)).map(PathBuf::as_path)
    }

    /// The repository whose own git directory is `dir`.
    pub fn with_git_dir(&self, dir: &Path) -> Option<&Watched> {
        self.entries.iter().find(|e| e.git_dir == dir)
    }

    /// Every repository sharing the git directory `common`: a family.
    pub fn sharing<'a>(&'a self, common: &'a Path) -> impl Iterator<Item = &'a Watched> {
        self.entries.iter().filter(move |e| e.common_dir == common)
    }

    /// The repository owning `path`: the longest entry that is an ancestor
    /// of it, or the entry itself. Repositories nest, so the longest match
    /// wins.
    pub fn owner(&self, path: &Path) -> Option<&Watched> {
        // Ancestors of `path` sort at or before it, longest last; scanning
        // backwards finds the longest first.
        let at = self.entries.partition_point(|e| e.path.as_path() <= path);
        self.entries[..at].iter().rev().find(|e| path.starts_with(&e.path))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every linked worktree whose own git directory is at or below `dir`.
    pub fn linked_under<'a>(&'a self, dir: &'a Path) -> impl Iterator<Item = &'a Watched> {
        self.entries.iter().filter(move |e| e.is_linked() && e.git_dir.starts_with(dir))
    }

    /// Every repository at or below `dir`.
    pub fn under<'a>(&'a self, dir: &'a Path) -> impl Iterator<Item = &'a Watched> {
        self.entries.iter().filter(move |e| e.path.starts_with(dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watched(path: &str) -> Watched {
        Watched::checkout(RepoId::from_canonical(path), path.into())
    }

    fn index(paths: &[&str]) -> Index {
        Index::new(paths.iter().map(|p| watched(p)))
    }

    fn owner(index: &Index, path: &str) -> Option<String> {
        index.owner(Path::new(path)).map(|w| w.path.display().to_string())
    }

    #[test]
    fn a_path_belongs_to_the_repository_containing_it() {
        let index = index(&["/work/api", "/work/web"]);
        assert_eq!(owner(&index, "/work/api/src/main.rs").as_deref(), Some("/work/api"));
        assert_eq!(owner(&index, "/work/web/.git/HEAD").as_deref(), Some("/work/web"));
    }

    #[test]
    fn the_repository_root_itself_belongs_to_it() {
        let index = index(&["/work/api"]);
        assert_eq!(owner(&index, "/work/api").as_deref(), Some("/work/api"));
    }

    #[test]
    fn the_longest_prefix_wins() {
        let index = index(&["/work/super", "/work/super/vendor/inner"]);
        assert_eq!(owner(&index, "/work/super/a.txt").as_deref(), Some("/work/super"));
        assert_eq!(
            owner(&index, "/work/super/vendor/inner/a.txt").as_deref(),
            Some("/work/super/vendor/inner")
        );
    }

    #[test]
    fn a_sibling_sharing_a_string_prefix_is_not_an_ancestor() {
        // `/work/api-old` shares the string prefix `/work/api` but is not
        // inside it: `Path::starts_with`, not `str::starts_with`.
        let index = index(&["/work/api"]);
        assert_eq!(owner(&index, "/work/api-old/src/main.rs"), None);
    }

    #[test]
    fn a_path_under_no_repository_has_no_owner() {
        let index = index(&["/work/api"]);
        assert_eq!(owner(&index, "/work/notes.txt"), None);
        assert_eq!(owner(&index, "/elsewhere/thing"), None);
        assert_eq!(owner(&Index::default(), "/work/api/a.txt"), None);
    }

    #[test]
    fn entries_that_sort_between_a_path_and_its_owner_are_stepped_over() {
        // `-` (0x2D) sorts before `/` (0x2F), so `/work/api-old` lands
        // between `/work/api` and `/work/api/src`.
        let index = index(&["/work/api", "/work/api-old", "/work/api-older"]);
        assert_eq!(owner(&index, "/work/api/src/main.rs").as_deref(), Some("/work/api"));
    }

    #[test]
    fn the_same_repository_twice_is_one_entry() {
        let index = Index::new([watched("/work/api"), watched("/work/api")]);
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn a_path_in_a_git_directory_finds_the_innermost_one() {
        let main = watched("/work/main");
        let wt = Watched::linked(
            RepoId::from_canonical("/elsewhere/wt"),
            "/elsewhere/wt".into(),
            "/work/main/.git/worktrees/wt".into(),
        );
        assert_eq!(wt.common_dir, Path::new("/work/main/.git"));
        let index = Index::new([main, wt]);
        let dir = |p: &str| index.git_dir_of(Path::new(p)).map(|d| d.display().to_string());
        assert_eq!(
            dir("/work/main/.git/worktrees/wt/HEAD").as_deref(),
            Some("/work/main/.git/worktrees/wt")
        );
        assert_eq!(dir("/work/main/.git/refs/heads/x").as_deref(), Some("/work/main/.git"));
        assert_eq!(dir("/work/main/src/a.rs"), None);
        assert_eq!(index.sharing(Path::new("/work/main/.git")).count(), 2);
    }

    #[test]
    fn everything_under_a_vanished_directory_is_reported() {
        let index = index(&["/work/a", "/work/b", "/other/c"]);
        let gone: Vec<_> =
            index.under(Path::new("/work")).map(|w| w.path.display().to_string()).collect();
        assert_eq!(gone, ["/work/a", "/work/b"]);
    }
}
