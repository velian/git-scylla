//! What each running scan is waiting for, and when it has settled.
//!
//! Four rules:
//!
//! 1. **A scan settles once, when its walk has reported back and every
//!    repository the walk found for it has been probed.** Not before: a
//!    `ScanDone` is the promise that every row the scan found is current.
//! 2. **A repository counts for every scan waiting on it.** Two scans can find
//!    the same repository, and one probe answers both. A probe nobody was
//!    waiting on changes no scan's progress.
//! 3. **A removed repository is owed nothing.** Its probe may never start, and
//!    one already in flight answers for a row the engine has dropped, so the
//!    scans waiting on it stop waiting.
//! 4. **A cancelled scan vouches for nowhere.** Its walk may have stopped
//!    anywhere, and one cut short cannot be told from one that had finished,
//!    so its [`Looked`] is empty whatever the walk reported.
//!
//! **Decides, does not do.** No tokio, no clock: it is told what happened and
//! asked what follows. The actor is its only caller, emits the progress and
//! the settling it reports, and owns everything a scan's walk and probes
//! share with the rest of the engine.

use crate::engine::{ScanId, ScanStatus};
use git_scylla_core::RepoId;
use git_scylla_discovery::{DiscoveryError, Walked};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// How many settled scans are remembered. Enough for a caller that lost a
/// `ScanDone` to ask about its own scan, which settled moments ago; not a
/// history anyone reads.
const HISTORY: usize = 16;

/// The running scans, and the outcome of the last few that settled.
pub struct Scans {
    running: BTreeMap<ScanId, Run>,
    /// The most recent settled scans and their errors, oldest first.
    history: VecDeque<(ScanId, Vec<DiscoveryError>)>,
    /// Whether any scan has settled yet.
    any_settled: bool,
}

struct Run {
    stop: Arc<AtomicBool>,
    walk_done: bool,
    looked: Looked,
    errors: Vec<DiscoveryError>,
    /// Every repository the walk found for this scan.
    accepted: HashSet<RepoId>,
    /// Those of them still owed a probe.
    pending: HashSet<RepoId>,
}

impl Run {
    fn settled(&self) -> bool {
        self.walk_done && self.pending.is_empty()
    }

    fn progress(&self) -> Progress {
        Progress { found: self.accepted.len(), probed: self.accepted.len() - self.pending.len() }
    }
}

/// How far a scan has got, as `ScanProgress` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub found: usize,
    pub probed: usize,
}

/// A scan that has just settled.
#[derive(Debug, PartialEq, Eq)]
pub struct Settled {
    pub id: ScanId,
    pub errors: Vec<DiscoveryError>,
    /// Where the walk looked, or nowhere if the scan was cancelled.
    pub looked: Looked,
}

impl Scans {
    pub fn new() -> Self {
        Self { running: BTreeMap::new(), history: VecDeque::new(), any_settled: false }
    }

    /// Scan `id` has started a walk that `stop` stops.
    pub fn started(&mut self, id: ScanId, stop: Arc<AtomicBool>) {
        let run = Run {
            stop,
            walk_done: false,
            looked: Looked::default(),
            errors: Vec::new(),
            accepted: HashSet::new(),
            pending: HashSet::new(),
        };
        self.running.insert(id, run);
    }

    /// The walk for `scan` found `repo`, which the scan now waits on until it
    /// has been probed. `None` for a scan that is not running.
    pub fn found(&mut self, scan: ScanId, repo: &RepoId) -> Option<Progress> {
        let run = self.running.get_mut(&scan)?;
        run.accepted.insert(repo.clone());
        run.pending.insert(repo.clone());
        Some(run.progress())
    }

    /// `repo` was probed. Every scan that was waiting on it, with its
    /// progress now.
    pub fn probed(&mut self, repo: &RepoId) -> Vec<(ScanId, Progress)> {
        self.running
            .iter_mut()
            .filter_map(|(id, run)| run.pending.remove(repo).then(|| (*id, run.progress())))
            .collect()
    }

    /// `repo` is gone, and the scans waiting on it stop waiting: a probe
    /// owed to it may never be started, and one in flight answers for a
    /// repository the engine no longer holds. Every scan that was waiting, with
    /// its progress now.
    pub fn removed(&mut self, repo: &RepoId) -> Vec<(ScanId, Progress)> {
        self.probed(repo)
    }

    /// The walk for `id` has reported back.
    pub fn walk_finished(&mut self, id: ScanId, errors: Vec<DiscoveryError>, looked: Looked) {
        if let Some(run) = self.running.get_mut(&id) {
            run.walk_done = true;
            run.errors = errors;
            run.looked = looked;
        }
    }

    /// Tell the scan's walk to stop. It still settles, once the walk has
    /// reported back and every repository it found has been probed.
    pub fn cancel(&self, id: ScanId) {
        if let Some(run) = self.running.get(&id) {
            run.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Stop every walk, as quitting does.
    pub fn cancel_all(&self) {
        for run in self.running.values() {
            run.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a scan has settled since the engine started: until one has,
    /// the snapshots are cached or partial, and nothing is fetched on them.
    pub fn first_settled(&self) -> bool {
        self.any_settled
    }

    /// No scan is running.
    pub fn is_empty(&self) -> bool {
        self.running.is_empty()
    }

    /// Every scan that has settled since last asked, each reported once.
    pub fn take_settled(&mut self) -> Vec<Settled> {
        let done: Vec<ScanId> =
            self.running.iter().filter(|(_, r)| r.settled()).map(|(id, _)| *id).collect();
        let mut settled = Vec::new();
        for id in done {
            let Some(run) = self.running.remove(&id) else { continue };
            self.any_settled = true;
            self.history.push_back((id, run.errors.clone()));
            if self.history.len() > HISTORY {
                self.history.pop_front();
            }
            // A cancelled walk may have stopped anywhere, and from here one cut
            // short cannot be told from one that had already finished.
            let looked =
                if run.stop.load(Ordering::Relaxed) { Looked::default() } else { run.looked };
            settled.push(Settled { id, errors: run.errors, looked });
        }
        settled
    }

    /// Where scan `id` stands, for a caller that may have missed its
    /// `ScanDone`.
    pub fn status(&self, id: ScanId) -> ScanStatus {
        if self.running.contains_key(&id) {
            return ScanStatus::Running;
        }
        self.history
            .iter()
            .find(|(scan, _)| *scan == id)
            .map_or(ScanStatus::Unknown, |(_, errors)| ScanStatus::Settled(errors.clone()))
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

    fn scan(n: u64) -> ScanId {
        ScanId(n)
    }

    fn flag() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn unreadable(path: &str) -> DiscoveryError {
        DiscoveryError::Unreadable { path: PathBuf::from(path), reason: "denied".into() }
    }

    #[test]
    fn a_walk_that_found_nothing_settles_the_scan_with_its_errors() {
        let mut s = Scans::new();
        s.started(scan(1), flag());
        assert_eq!(s.status(scan(1)), ScanStatus::Running);
        assert_eq!(s.take_settled(), Vec::new(), "nothing has finished");

        s.walk_finished(scan(1), vec![unreadable("/a")], Looked::default());
        let settled = s.take_settled();
        assert_eq!(
            settled,
            vec![Settled {
                id: scan(1),
                errors: vec![unreadable("/a")],
                looked: Looked::default()
            }]
        );
        assert_eq!(s.status(scan(1)), ScanStatus::Settled(vec![unreadable("/a")]));
        assert_eq!(s.take_settled(), Vec::new(), "a scan settles once");
    }

    fn repo(name: &str) -> RepoId {
        RepoId::from_canonical(format!("/r/{name}"))
    }

    #[test]
    fn a_scan_waits_for_every_repository_it_found_to_be_probed() {
        let mut s = Scans::new();
        s.started(scan(1), flag());
        assert_eq!(s.found(scan(1), &repo("a")), Some(Progress { found: 1, probed: 0 }));
        assert_eq!(s.found(scan(1), &repo("b")), Some(Progress { found: 2, probed: 0 }));
        s.walk_finished(scan(1), Vec::new(), Looked::default());
        assert_eq!(s.take_settled(), Vec::new(), "two probes are still owed");

        assert_eq!(s.probed(&repo("a")), vec![(scan(1), Progress { found: 2, probed: 1 })]);
        assert_eq!(s.take_settled(), Vec::new(), "one probe is still owed");
        assert_eq!(s.status(scan(1)), ScanStatus::Running);

        assert_eq!(s.probed(&repo("b")), vec![(scan(1), Progress { found: 2, probed: 2 })]);
        assert_eq!(s.take_settled().len(), 1);
    }

    #[test]
    fn a_probe_counts_only_for_the_scans_that_were_waiting_on_it() {
        let mut s = Scans::new();
        s.started(scan(1), flag());
        s.started(scan(2), flag());
        s.found(scan(1), &repo("a"));
        assert_eq!(s.found(scan(9), &repo("x")), None, "no such scan");

        assert_eq!(s.probed(&repo("x")), Vec::new(), "nobody was waiting on it");
        assert_eq!(s.probed(&repo("a")), vec![(scan(1), Progress { found: 1, probed: 1 })]);
        assert_eq!(s.probed(&repo("a")), Vec::new(), "a second answer is no news");
    }

    #[test]
    fn a_repository_removed_while_awaited_is_no_longer_awaited() {
        let mut s = Scans::new();
        s.started(scan(1), flag());
        s.found(scan(1), &repo("a"));
        s.found(scan(1), &repo("gone"));
        s.walk_finished(scan(1), Vec::new(), Looked::default());
        s.probed(&repo("a"));

        // Its probe's answer may never come; the scan must not wait for it.
        assert_eq!(s.removed(&repo("gone")), vec![(scan(1), Progress { found: 2, probed: 2 })]);
        assert_eq!(s.take_settled().len(), 1);

        // And an answer that does come later is nobody's.
        assert_eq!(s.probed(&repo("gone")), Vec::new());
    }

    fn looked(root: &str) -> Looked {
        Looked { roots: vec![PathBuf::from(root)], unread: Vec::new() }
    }

    #[test]
    fn a_settled_scan_says_where_its_walk_looked() {
        let mut s = Scans::new();
        s.started(scan(1), flag());
        s.walk_finished(scan(1), Vec::new(), looked("/home"));
        let settled = s.take_settled().pop().unwrap();
        assert!(settled.looked.covers(Path::new("/home/r")));
        assert!(!settled.looked.covers(Path::new("/drive/r")));
    }

    #[test]
    fn a_cancelled_scan_vouches_for_nowhere_and_still_settles() {
        let mut s = Scans::new();
        let stop = flag();
        s.started(scan(1), Arc::clone(&stop));
        s.cancel(scan(1));
        assert!(stop.load(Ordering::Relaxed), "the walk was not told to stop");

        // The walk may have stopped anywhere: one cut short cannot be told
        // from one that had already finished.
        s.walk_finished(scan(1), Vec::new(), looked("/home"));
        let settled = s.take_settled().pop().unwrap();
        assert!(!settled.looked.covers(Path::new("/home/r")));
    }

    #[test]
    fn cancelling_everything_stops_every_walk() {
        let mut s = Scans::new();
        let (one, two) = (flag(), flag());
        s.started(scan(1), Arc::clone(&one));
        s.started(scan(2), Arc::clone(&two));
        s.cancel_all();
        assert!(one.load(Ordering::Relaxed) && two.load(Ordering::Relaxed));
        assert!(!s.is_empty(), "a cancelled scan runs until its walk reports back");
    }

    #[test]
    fn the_first_scan_to_settle_is_what_automatic_fetching_waits_for() {
        let mut s = Scans::new();
        assert!(!s.first_settled());
        s.started(scan(1), flag());
        s.started(scan(2), flag());
        s.found(scan(2), &repo("a"));
        s.walk_finished(scan(2), Vec::new(), Looked::default());
        s.take_settled();
        assert!(!s.first_settled(), "scan 2 is still waiting on a probe");

        s.walk_finished(scan(1), Vec::new(), Looked::default());
        s.take_settled();
        assert!(s.first_settled(), "scan 1 settled, whatever scan 2 is doing");

        s.started(scan(3), flag());
        assert!(s.first_settled(), "a later scan does not take it back");
    }
}
