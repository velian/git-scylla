//! The actor's repositories: how rows arrive (a scan's walk, a discover
//! invalidation, the startup cache), how they are kept current (probes), and
//! how they go (a removal, or a settled scan that did not find a cached row).

use super::fetch::carried_health;
use super::{Actor, Internal};
use crate::handle::{Event, ScanId};
use crate::probe_traffic::Why;
use crate::scans::{self, Progress};
use crate::startup_cache::Looked;
use crate::Selection;
use git_scylla_core::{ProbeOutcome, RepoId, RepoKind, RepoSnapshot};
use git_scylla_discovery::{DiscoveryError, RepoFound, WalkOptions, Walker};
use git_scylla_probe::ProbeRequest;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tokio::sync::mpsc;

impl Actor {
    /// Start a scan of `roots`: serve the startup cache if this is the first
    /// scan, then walk.
    pub(super) fn start_scan(&mut self, roots: Vec<PathBuf>, nested: bool) -> ScanId {
        self.serve_cache(&roots);
        let id = ScanId(self.next_scan);
        self.next_scan += 1;
        let options =
            WalkOptions { nested: nested || self.config.nested, max_depth: self.config.max_depth };
        let stop = self.start_walk(roots, options, Some(id));
        self.scans.started(id, stop);
        id
    }

    /// A walk found a repository: hold it, owe it a probe, and count it for
    /// the scan that found it, if there is one.
    pub(super) fn found_repo(&mut self, scan: Option<ScanId>, found: RepoFound) {
        let id = found.id.clone();
        self.found.insert(id.clone(), found);
        let progress = scan.and_then(|s| Some((s, self.scans.found(s, &id)?)));
        self.request_probe(&id);
        if let Some((scan, progress)) = progress {
            self.emit_scan_progress(scan, progress);
        }
    }

    pub(super) fn walk_finished(
        &mut self,
        scan: Option<ScanId>,
        errors: Vec<DiscoveryError>,
        looked: Looked,
    ) {
        for e in &errors {
            tracing::debug!(error = %e, "discovery");
        }
        if let Some(scan) = scan {
            self.scans.walk_finished(scan, errors, looked);
        }
        self.settle_scans();
    }

    /// A probe answered. Store what it read if the repository is still held,
    /// and count the answer for every scan and undo waiting on it.
    pub(super) fn probed(&mut self, mut snap: RepoSnapshot, started: u64) {
        self.traffic.finished(&snap.id);
        let snap_id = snap.id.clone();
        let waiting = self.scans.probed(&snap.id);
        // A probe can still be running when its repository is reported
        // gone: deleting a directory touches the worktree, which asks
        // for a re-probe, before the git directory goes. Its answer is
        // about a repository the engine no longer holds, and storing it
        // would put back a row that every job would fail on. A scan
        // waiting on it has still had its answer, so it may settle.
        if self.found.contains_key(&snap.id) {
            snap.fetch = carried_health(self.snapshots.get(&snap.id), snap.fetch, &snap.outcome);
            snap.watched = self.watched.contains(&snap.id);
            self.snapshots.insert(snap.id.clone(), snap.clone());
            self.cache.confirmed(&snap.id);
            self.emit(Event::ReposUpserted(vec![snap]));
        }
        for (scan, progress) in waiting {
            self.emit_scan_progress(scan, progress);
        }
        self.settle_scans();
        self.undo_probed(&snap_id, started);
    }

    pub(super) fn serve_cache(&mut self, roots: &[PathBuf]) {
        if !self.cache.serve(self.config.cache, roots) {
            return;
        }
        let Some(cache) = git_scylla_store::Cache::load_for(roots) else { return };
        if cache.repos.is_empty() {
            return;
        }
        let mut repos = cache.repos;
        for snap in &mut repos {
            snap.from_cache = true;
            self.snapshots.insert(snap.id.clone(), snap.clone());
        }
        self.cache.served(repos.iter().map(|s| (s.id.clone(), s.path.as_path())));
        tracing::debug!(rows = repos.len(), "served the startup cache");
        self.emit(Event::ReposUpserted(repos));
    }

    /// Write the startup cache, if a write is due. Every row the engine
    /// holds goes in, those still from the cache as they were read.
    pub(super) fn flush_cache(&mut self) {
        let Some(roots) = self.cache.write_due(self.config.cache) else { return };
        let repos: Vec<RepoSnapshot> = self.snapshots.values().cloned().collect();
        if let Err(e) = git_scylla_store::Cache::new(roots, repos, SystemTime::now()).save() {
            tracing::warn!(%e, "could not write the startup cache");
        }
    }

    pub(super) fn on_invalidation(&mut self, what: git_scylla_watch::Invalidation) {
        use git_scylla_watch::Invalidation;
        match what {
            Invalidation::Repos(ids) => {
                for id in ids {
                    // Ignored for a repository the engine no longer holds.
                    if self.found.contains_key(&id) {
                        self.traffic.note(&id, Why::Observed);
                    }
                }
            }
            Invalidation::Gone(ids) => {
                self.remove_repos(ids);
                self.settle_scans();
            }
            Invalidation::Discover(path) => self.discover(path),
            // The backend lost history, so nothing says which repositories
            // changed: every one the engine holds is owed a definite probe,
            // through the same path as any other, so one holding a job is
            // probed once the job finishes. No walk: re-probing is the whole
            // of what is owed, and a walk per repository would be a walker
            // apiece to say so.
            Invalidation::Rescan => {
                let known: Vec<RepoId> = self.found.keys().cloned().collect();
                for id in &known {
                    self.request_probe(id);
                }
            }
        }
    }

    pub(super) fn remove_repos(&mut self, ids: Vec<RepoId>) {
        let removed: Vec<RepoId> = ids
            .into_iter()
            .filter(|id| {
                let busy = self.sched.is_busy(id);
                if !busy {
                    self.snapshots.remove(id);
                    self.found.remove(id);
                    self.traffic.forget(id);
                }
                !busy
            })
            .collect();
        if removed.is_empty() {
            return;
        }
        self.cache.removed(&removed);
        let progress: Vec<(ScanId, Progress)> =
            removed.iter().flat_map(|id| self.scans.removed(id)).collect();
        self.emit(Event::ReposRemoved(removed));
        for (scan, progress) in progress {
            self.emit_scan_progress(scan, progress);
        }
    }

    pub(super) fn discover(&mut self, path: PathBuf) {
        let options = WalkOptions { nested: self.config.nested, max_depth: self.config.max_depth };
        self.start_walk(vec![path], options, None);
    }

    /// Walk `roots`, reporting each repository found and then the walk's end,
    /// attributed to `scan` if there is one. The one place a walk is started,
    /// so a scan and a discover cannot come to differ in what they report.
    ///
    /// Returns the flag that stops the walk.
    pub(super) fn start_walk(
        &self,
        roots: Vec<PathBuf>,
        options: WalkOptions,
        scan: Option<ScanId>,
    ) -> Arc<AtomicBool> {
        let walker = Walker::new(roots).options(options);
        let stop = walker.cancel_flag();
        let (found_tx, mut found_rx) = mpsc::unbounded_channel();
        let internal = self.internal.clone();
        let walk = tokio::task::spawn_blocking(move || {
            let walked = walker.walk(found_tx);
            let looked = Looked::after(&walked);
            (walked.errors, looked)
        });
        tokio::spawn(async move {
            while let Some(found) = found_rx.recv().await {
                if internal.send(Internal::Found { scan, found }).await.is_err() {
                    return;
                }
            }
            let (errors, looked) = match walk.await {
                Ok(walked) => walked,
                Err(e) => (
                    vec![DiscoveryError::Unreadable {
                        path: PathBuf::new(),
                        reason: format!("the walk task failed: {e}"),
                    }],
                    Looked::default(),
                ),
            };
            let _ = internal.send(Internal::WalkFinished { scan, errors, looked }).await;
        });
        stop
    }

    pub(super) fn request_probe(&mut self, repo: &RepoId) {
        if !self.found.contains_key(repo) {
            return;
        }
        self.traffic.note(repo, Why::Definite);
    }

    /// Start a probe for every repository owed one that no job is holding.
    pub(super) fn start_probes(&mut self) {
        let can_start = |r: &RepoId| !self.sched.is_busy(r) && self.found.contains_key(r);
        for repo in self.traffic.take_ready(Instant::now(), can_start) {
            self.spawn_probe(&repo);
        }
    }

    pub(super) fn spawn_probe(&mut self, repo: &RepoId) {
        let Some(found) = self.found.get(repo).cloned() else {
            self.traffic.finished(repo);
            return;
        };
        let (probe, internal, slots) =
            (Arc::clone(&self.probe), self.internal.clone(), Arc::clone(&self.probe_slots));
        let timeout = self.config.probe_timeout;
        let started = self.next_probe;
        self.next_probe += 1;
        tokio::spawn(async move {
            let _permit = slots.acquire().await.expect("probe semaphore");
            // The timeout runs from here, not from the request: a probe
            // waiting for a slot has not started. The probe is told its
            // deadline, and is also held to it, so no probe holds a slot for
            // longer than one timeout whether or not it honours the deadline.
            let deadline = Instant::now() + timeout;
            let (id, kind) = (found.id.clone(), found.kind.clone());
            let snap = tokio::time::timeout_at(
                deadline.into(),
                probe.probe(ProbeRequest { found, deadline }),
            )
            .await
            .unwrap_or_else(|_| {
                RepoSnapshot::failed(id, kind, SystemTime::now(), ProbeOutcome::Timeout)
            });
            let _ = internal.send(Internal::Probed { snap: Box::new(snap), started }).await;
        });
    }

    /// Announce every scan that has settled, after removing the cached rows
    /// it should have found and did not. That can settle another scan that
    /// was waiting on one of them, which is announced in turn.
    pub(super) fn settle_scans(&mut self) {
        loop {
            let settled = self.scans.take_settled();
            if settled.is_empty() {
                return;
            }
            for scans::Settled { id, errors, looked } in settled {
                let unconfirmed = self.cache.unconfirmed(&looked);
                if !unconfirmed.is_empty() {
                    self.remove_repos(unconfirmed);
                }
                self.emit(Event::ScanDone { scan: id, errors });
            }
        }
    }

    pub(super) fn emit_scan_progress(&self, scan: ScanId, progress: Progress) {
        let Progress { found, probed } = progress;
        self.emit(Event::ScanProgress { scan, found, probed });
    }

    /// Take the watcher's index as the watched set, and announce every row
    /// whose `watched` flag changes as a result.
    pub(super) fn set_watched(&mut self, covered: HashSet<RepoId>) {
        self.watched = covered;
        let moved: Vec<RepoSnapshot> = self
            .snapshots
            .values_mut()
            .filter(|s| s.watched != self.watched.contains(&s.id))
            .map(|s| {
                s.watched = !s.watched;
                s.clone()
            })
            .collect();
        if !moved.is_empty() {
            self.emit(Event::ReposUpserted(moved));
        }
    }

    /// Every row, as the watcher indexes it: with the git directories
    /// discovery found for it.
    pub(super) fn watched_rows(&self) -> Vec<git_scylla_watch::Watched> {
        self.sorted_snapshots().into_iter().filter_map(|s| self.watched_as(s)).collect()
    }

    /// How the watcher should index a row.
    ///
    /// A linked worktree's git directory is wherever discovery found it, so
    /// a row restored from the cache and not yet found again is left out: no
    /// change to it can be attributed until it is.
    pub(super) fn watched_as(&self, s: RepoSnapshot) -> Option<git_scylla_watch::Watched> {
        use git_scylla_watch::Watched;
        let found = self.found.get(&s.id);
        Some(match &s.kind {
            RepoKind::Bare => Watched::bare(s.id, s.path),
            RepoKind::Worktree { .. } => {
                Watched::linked(s.id, s.path, found?.per_worktree_dir.clone())
            }
            RepoKind::Normal | RepoKind::Submodule { .. } => Watched::checkout(s.id, s.path),
        })
    }

    /// The repositories `sel` matches, by path.
    pub(super) fn select(&self, sel: &Selection) -> Vec<RepoId> {
        let mut matched: Vec<&RepoSnapshot> =
            self.snapshots.values().filter(|s| sel.contains(s)).collect();
        matched.sort_by(|a, b| a.path.cmp(&b.path));
        matched.into_iter().map(|s| s.id.clone()).collect()
    }
}
