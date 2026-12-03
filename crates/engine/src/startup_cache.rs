//! The startup cache's rules: when it is served, which of its rows a scan
//! may drop, and when it is written back.
//!
//! Four rules:
//!
//! 1. **Served once, before the first walk.** The first scan asked for gets
//!    the rows the file holds for its roots, so a window has rows before it
//!    has a scan. Never again: a later scan would put back rows the engine
//!    has since dropped.
//! 2. **A cached row stands until something has looked.** A probe confirms
//!    it, and it is the engine's own row from then on. One a scan's walk
//!    should have found and did not is unconfirmed, and goes — but only under
//!    the roots the walk opened and could read ([`Looked`]). Anywhere else,
//!    not finding it says nothing: a drive that is not mounted keeps its rows.
//! 3. **Written only when something changed.** A probe stored, a fetch
//!    recorded, a row removed. Serving the cache is not a change, and a quiet
//!    engine does not rewrite its file.
//! 4. **Rows still from the cache are written back as they were read.**
//!    Nothing has looked where they are, so the file is the only record of
//!    them — fetch health included — and leaving them out would lose it as
//!    surely as removing them. So what is written is every row the engine
//!    holds, under the roots of the latest scan.
//!
//! **Decides, does not do.** No tokio, no I/O, no clock. Reading and writing
//! the file stay with the actor, which asks here whether to and acts on the
//! answer; the cache mode stays in the engine's configuration and is passed
//! in.

use crate::engine::CacheMode;
use git_scylla_core::RepoId;
use git_scylla_discovery::{DiscoveryError, Walked};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What the engine knows about its startup cache.
#[derive(Debug, Default)]
pub struct StartupCache {
    /// Rows served from the file and not yet confirmed by a probe, with
    /// where each is.
    from_cache: BTreeMap<RepoId, PathBuf>,
    served: bool,
    dirty: bool,
    /// The roots of the latest scan, which the file is kept for.
    roots: Vec<PathBuf>,
}

impl StartupCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// A scan of `roots` is starting. Whether the actor should serve the
    /// file's rows for them now — after which it says what it served, with
    /// [`Self::served`].
    pub fn serve(&mut self, mode: CacheMode, roots: &[PathBuf]) -> bool {
        self.roots = roots.to_vec();
        if mode == CacheMode::Off || self.served {
            return false;
        }
        self.served = true;
        true
    }

    /// These rows were served from the file.
    pub fn served<'a>(&mut self, rows: impl IntoIterator<Item = (RepoId, &'a Path)>) {
        self.from_cache.extend(rows.into_iter().map(|(id, path)| (id, path.to_path_buf())));
    }

    /// A probe of `repo` was stored. Its row is the engine's own now.
    pub fn confirmed(&mut self, repo: &RepoId) {
        self.from_cache.remove(repo);
        self.dirty = true;
    }

    /// These rows were removed.
    pub fn removed(&mut self, repos: &[RepoId]) {
        for repo in repos {
            self.from_cache.remove(repo);
        }
        self.dirty = true;
    }

    /// Something the file records changed.
    pub fn changed(&mut self) {
        self.dirty = true;
    }

    /// The cached rows a settled scan, whose walk looked where `looked`
    /// says, should have found and did not.
    pub fn unconfirmed(&self, looked: &Looked) -> Vec<RepoId> {
        self.from_cache
            .iter()
            .filter(|(_, path)| looked.covers(path))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// The roots to write the file for, if a write is due — once per change.
    /// What is written under them is every row the engine holds.
    pub fn write_due(&mut self, mode: CacheMode) -> Option<Vec<PathBuf>> {
        if mode != CacheMode::ReadWrite || !self.dirty || self.roots.is_empty() {
            return None;
        }
        self.dirty = false;
        Some(self.roots.clone())
    }
}

/// Where a scan's walk looked, thoroughly enough that a cached row it did not
/// find there can be taken to be gone.
///
/// Only such a row may be removed. Anywhere else, not finding a repository
/// says nothing about it — a drive that is not mounted, a directory the walk
/// could not read — and removing its row would throw away the one record of
/// it, fetch health included, on the strength of not having looked.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Looked {
    /// The roots the walk could open, canonical, as the rows' paths are.
    roots: Vec<PathBuf>,
    /// Directories under them that it could not read.
    unread: Vec<PathBuf>,
}

impl Looked {
    /// What a finished walk vouches for.
    pub fn after(walked: &Walked) -> Self {
        // Past its limit the walk counts unreadable directories without
        // naming them, and one could be anywhere.
        if walked.errors.iter().any(|e| matches!(e, DiscoveryError::MoreUnreadable(_))) {
            return Self::default();
        }
        let unread = walked
            .errors
            .iter()
            .filter_map(|e| match e {
                DiscoveryError::Unreadable { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        Self { roots: walked.roots.clone(), unread }
    }

    pub fn covers(&self, path: &Path) -> bool {
        self.roots.iter().any(|r| path.starts_with(r))
            && !self.unread.iter().any(|d| path.starts_with(d))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn repo(path: &str) -> RepoId {
        RepoId::from_canonical(path)
    }

    fn roots(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    /// What a walk of `roots` that opened every one of them vouches for.
    fn walked(paths: &[&str]) -> Looked {
        Looked::after(&Walked { found: 0, roots: roots(paths), errors: Vec::new() })
    }

    fn served(rows: &[&str]) -> StartupCache {
        let mut c = StartupCache::new();
        assert!(c.serve(CacheMode::ReadWrite, &roots(&["/home"])));
        c.served(rows.iter().map(|p| (repo(p), Path::new(p))));
        c
    }

    #[test]
    fn the_cache_is_served_once_and_never_when_it_is_off() {
        let mut c = StartupCache::new();
        assert!(!c.serve(CacheMode::Off, &roots(&["/home"])));
        assert!(!c.serve(CacheMode::Off, &roots(&["/home"])));

        let mut c = StartupCache::new();
        assert!(c.serve(CacheMode::Read, &roots(&["/home"])));
        assert!(!c.serve(CacheMode::Read, &roots(&["/home"])), "a second scan served it again");
    }

    #[test]
    fn a_cached_row_is_unconfirmed_only_where_the_walk_looked() {
        let c = served(&["/home/a", "/drive/b"]);
        assert_eq!(c.unconfirmed(&walked(&["/home"])), vec![repo("/home/a")]);
        assert_eq!(c.unconfirmed(&Looked::default()), Vec::<RepoId>::new());
    }

    #[test]
    fn a_probed_or_removed_row_is_no_longer_the_cache_s_to_vouch_for() {
        let mut c = served(&["/home/a", "/home/b", "/home/c"]);
        c.confirmed(&repo("/home/a"));
        c.removed(&[repo("/home/b")]);
        assert_eq!(c.unconfirmed(&walked(&["/home"])), vec![repo("/home/c")]);
    }

    #[test]
    fn serving_the_cache_is_not_a_change_to_write_back() {
        let mut c = served(&["/home/a"]);
        assert_eq!(c.write_due(CacheMode::ReadWrite), None);
    }

    #[test]
    fn a_change_is_written_once_and_only_when_writing_is_on() {
        let mut c = served(&["/home/a"]);
        c.confirmed(&repo("/home/a"));
        assert_eq!(c.write_due(CacheMode::Read), None, "read-only wrote");
        assert_eq!(c.write_due(CacheMode::ReadWrite), Some(roots(&["/home"])));
        assert_eq!(c.write_due(CacheMode::ReadWrite), None, "written twice for one change");

        c.changed();
        assert_eq!(c.write_due(CacheMode::ReadWrite), Some(roots(&["/home"])));
        c.removed(&[repo("/home/a")]);
        assert_eq!(c.write_due(CacheMode::ReadWrite), Some(roots(&["/home"])));
    }

    #[test]
    fn nothing_is_written_before_a_scan_has_named_its_roots() {
        let mut c = StartupCache::new();
        c.changed();
        assert_eq!(c.write_due(CacheMode::ReadWrite), None);
    }

    #[test]
    fn the_roots_written_are_the_latest_scan_s() {
        let mut c = served(&[]);
        c.serve(CacheMode::ReadWrite, &roots(&["/elsewhere"]));
        c.changed();
        assert_eq!(c.write_due(CacheMode::ReadWrite), Some(roots(&["/elsewhere"])));
    }
}
