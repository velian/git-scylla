use crate::{FetchHealth, FetchSchedule, FetchStatus, Oid, RepoId};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::SystemTime;

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
/// Everything the tool knows about one repository at one instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSnapshot {
    pub id: RepoId,
    pub path: PathBuf,
    pub kind: RepoKind,
    /// What `HEAD` names.
    ///
    /// `None` when the probe failed: nothing was read, so there is no head
    /// to report — not a detached one, not any other.
    pub head: Option<Head>,
    /// The commit `HEAD` resolves to.
    ///
    /// `None` for an unborn branch.
    pub head_oid: Option<Oid>,
    pub upstream: Option<Upstream>,
    /// Fetchable targets. `Remote::host` is the per-host concurrency bucket key
    /// for automatic fetching.
    pub remotes: Vec<Remote>,
    pub work: WorkTree,
    pub op: Option<InProgress>,
    /// Entries on the stash stack this repository can pop from.
    ///
    /// The stack is shared by a repository and its linked worktrees, so a
    /// worktree reports the main repository's count here. What a row *shows*
    /// is [`Self::own_stashes`].
    pub stashes: u32,
    /// Auto-fetch bookkeeping. Engine-maintained, never probed.
    pub fetch: FetchHealth,
    #[serde(with = "crate::serde_time")]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub probed_at: SystemTime,
    pub outcome: ProbeOutcome,
    /// Restored from a previous run's cache and not yet re-read.
    #[serde(default)]
    pub from_cache: bool,
    /// A watcher's index holds this repository, so a change in it would
    /// re-probe it.
    #[serde(default, skip_serializing)]
    pub watched: bool,
}

impl RepoSnapshot {
    /// No staged, modified, untracked or conflicted paths.
    ///
    /// A bare repository is vacuously clean; callers must also consult [`Self::op`].
    pub fn is_clean(&self) -> bool {
        self.work.is_clean()
    }

    /// Did the probe that produced this snapshot succeed?
    pub fn is_trustworthy(&self) -> bool {
        matches!(self.outcome, ProbeOutcome::Ok)
    }

    /// Whether reaching this repository's remotes needs a network at all.
    ///
    /// `Remote::host` is `None` for a path remote, which is as reachable with
    /// the wifi off as with it on — so anything that refuses work for want of
    /// a network has to ask this first.
    pub fn has_remote_host(&self) -> bool {
        self.remotes.iter().any(|r| r.host.is_some())
    }

    /// Is this older than `max_age`, or the product of a probe that failed?
    ///
    /// A snapshot from the future is treated as fresh.
    pub fn is_stale(&self, now: SystemTime, max_age: std::time::Duration) -> bool {
        if self.from_cache || !self.is_trustworthy() {
            return true;
        }
        if self.watched {
            return false;
        }
        now.duration_since(self.probed_at).is_ok_and(|age| age > max_age)
    }

    /// The stash count this repository's row owns: the stack's size on the
    /// main repository, nothing on a linked worktree.
    ///
    /// Showing the shared count on every worktree would read as each having a
    /// stack of its own. A worktree whose main repository is not a row shows
    /// nothing either, rather than a count it does not own.
    pub fn own_stashes(&self) -> u32 {
        match self.kind {
            RepoKind::Worktree { .. } => 0,
            _ => self.stashes,
        }
    }

    /// The repository whose git directory this one shares: see
    /// [`RepoKind::family`].
    pub fn family(&self) -> &RepoId {
        self.kind.family(&self.id)
    }

    pub fn branch(&self) -> Option<&str> {
        match self.head.as_ref()? {
            Head::Branch(b) | Head::Unborn(b) => Some(b),
            Head::Detached(_) => None,
        }
    }

    /// The compact status column, e.g. `↑3 ↓7 ●2 +1 ?4`.
    ///
    /// No upstream renders as `-`, never as `↑0 ↓0`. A deleted remote-tracking
    /// ref renders as `↑? ↓?`, never as in-sync.
    pub fn status_line(&self) -> String {
        let mut parts = Vec::new();
        if !self.kind.has_worktree() {
            parts.push("bare".to_string());
        }
        match &self.upstream {
            None if self.kind.has_worktree() => parts.push("-".to_string()),
            None => {}
            Some(up) => match &up.sync {
                None => parts.push("\u{2191}? \u{2193}?".to_string()),
                Some(ab) => {
                    if ab.ahead > 0 {
                        parts.push(format!("\u{2191}{}", ab.ahead));
                    }
                    if ab.behind > 0 {
                        parts.push(format!("\u{2193}{}", ab.behind));
                    }
                }
            },
        }
        if self.work.modified > 0 {
            parts.push(format!("\u{25cf}{}", self.work.modified));
        }
        if self.work.staged > 0 {
            parts.push(format!("+{}", self.work.staged));
        }
        if self.work.untracked > 0 {
            parts.push(format!("?{}", self.work.untracked));
        }
        if self.work.conflicted > 0 {
            parts.push(format!("\u{00d7}{}", self.work.conflicted));
        }
        if self.own_stashes() > 0 {
            parts.push(format!("\u{2691}{}", self.own_stashes()));
        }
        if let Some(op) = self.op {
            parts.push(format!("[{op}]"));
        }
        if matches!(self.outcome, ProbeOutcome::Timeout) {
            parts.push("[timeout]".to_string());
        }
        parts.join(" ")
    }

    /// Fetch **health**, not a fetch timestamp.
    pub fn fetch_status(&self) -> FetchStatus {
        match &self.fetch.schedule {
            FetchSchedule::Disabled => {
                if self.remotes.is_empty() {
                    FetchStatus::NoRemote
                } else {
                    FetchStatus::Off
                }
            }
            FetchSchedule::Quarantined { last_error, .. } => {
                FetchStatus::Quarantined { reason: last_error.clone() }
            }
            FetchSchedule::BackingOff { until, failures } => {
                FetchStatus::BackingOff { until: *until, failures: *failures }
            }
            FetchSchedule::Due(_) => {
                match self.upstream.as_ref().and_then(|u| u.last_fetch).or(self.fetch.last_success)
                {
                    Some(at) => FetchStatus::Fetched { at },
                    None => FetchStatus::Never,
                }
            }
        }
    }

    /// A clean repository at `path`, on `main`, tracking nothing.
    ///
    /// `probed_at` is `SystemTime::UNIX_EPOCH`.
    #[cfg(any(test, feature = "testkit"))]
    pub fn stub(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            id: RepoId::from_canonical(path.clone()),
            path,
            kind: RepoKind::Normal,
            head: Some(Head::Branch("main".into())),
            head_oid: None,
            upstream: None,
            remotes: Vec::new(),
            work: WorkTree::default(),
            op: None,
            stashes: 0,
            fetch: FetchHealth::disabled(),
            probed_at: SystemTime::UNIX_EPOCH,
            outcome: ProbeOutcome::Ok,
            from_cache: false,
            watched: false,
        }
    }

    /// A snapshot for a repository we could not probe.
    ///
    /// Nothing was read, so `head` is `None` and the counts are zero; callers
    /// must gate on [`Self::is_trustworthy`] before trusting either.
    pub fn failed(id: RepoId, kind: RepoKind, at: SystemTime, outcome: ProbeOutcome) -> Self {
        Self {
            path: id.path().to_path_buf(),
            id,
            kind,
            head: None,
            head_oid: None,
            upstream: None,
            remotes: Vec::new(),
            work: WorkTree::default(),
            op: None,
            stashes: 0,
            fetch: FetchHealth::disabled(),
            probed_at: at,
            outcome,
            from_cache: false,
            watched: false,
        }
    }
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value")]
pub enum RepoKind {
    Normal,
    /// No worktree, so working-tree state does not apply.
    Bare,
    /// `.git` is a file pointing into the main repository's `worktrees/`.
    Worktree {
        main: RepoId,
    },
    /// `.git` is a file pointing into the parent's `modules/`.
    Submodule {
        parent: RepoId,
    },
}

impl RepoKind {
    /// Does this kind have a working tree whose state is meaningful?
    pub fn has_worktree(&self) -> bool {
        !matches!(self, RepoKind::Bare)
    }

    /// The key of the **family** the repository `id` of this kind belongs to.
    ///
    /// A main repository and its linked worktrees share one git common
    /// directory: refs, remotes, config, stash and objects. A worktree's
    /// family is its main repository; any other repository is its own.
    pub fn family<'a>(&'a self, id: &'a RepoId) -> &'a RepoId {
        match self {
            RepoKind::Worktree { main } => main,
            RepoKind::Normal | RepoKind::Bare | RepoKind::Submodule { .. } => id,
        }
    }
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value")]
pub enum Head {
    Branch(String),
    Detached(Oid),
    /// A fresh `git init`: `HEAD` names a branch that does not exist yet.
    Unborn(String),
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
/// Where the current branch stands against its configured upstream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upstream {
    /// The remote's name — `"origin"`. What a targeted fetch fetches.
    pub remote: String,
    /// The short tracking ref — `"origin/main"`.
    pub remote_ref: String,
    /// `None` when the upstream is configured but its remote-tracking ref does
    /// not exist.
    pub sync: Option<AheadBehind>,
    /// Mtime of `FETCH_HEAD`, set by any fetch including the user's own.
    /// Distinct from [`FetchHealth::last_success`], which only this tool's
    /// scheduler writes.
    #[serde(with = "crate::serde_time::option")]
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub last_fetch: Option<SystemTime>,
}

impl Upstream {
    /// The upstream is configured but its remote-tracking ref is gone.
    pub fn is_gone(&self) -> bool {
        self.sync.is_none()
    }

    /// Commits on this branch and not upstream — "committed but not pushed".
    /// `None` when the tracking ref is gone.
    pub fn ahead(&self) -> Option<u32> {
        self.sync.as_ref().map(|s| s.ahead)
    }

    /// Commits upstream and not here, **as of the last fetch**.
    pub fn behind(&self) -> Option<u32> {
        self.sync.as_ref().map(|s| s.behind)
    }
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AheadBehind {
    pub ahead: u32,
    pub behind: u32,
}

impl AheadBehind {
    pub fn diverged(&self) -> bool {
        self.ahead > 0 && self.behind > 0
    }
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    /// `"origin"`.
    pub name: String,
    /// Host parsed from the configured URL. `None` for a path remote or an
    /// unparseable URL.
    pub host: Option<String>,
    /// The repository's page on that host, derived from the same URL. `None`
    /// wherever `host` is, and for a URL that names no repository.
    #[serde(default)]
    pub web: Option<String>,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
/// Path counts, by which side of the index they differ on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkTree {
    /// Index vs `HEAD`.
    pub staged: u32,
    /// Worktree vs index.
    pub modified: u32,
    pub untracked: u32,
    pub conflicted: u32,
}

impl WorkTree {
    pub fn is_clean(&self) -> bool {
        self.staged == 0 && self.modified == 0 && self.untracked == 0 && self.conflicted == 0
    }
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
/// A multi-step git operation the user left half-finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InProgress {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Bisect,
}

impl std::fmt::Display for InProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            InProgress::Merge => "merge",
            InProgress::Rebase => "rebase",
            InProgress::CherryPick => "cherry-pick",
            InProgress::Revert => "revert",
            InProgress::Bisect => "bisect",
        })
    }
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value")]
pub enum ProbeOutcome {
    Ok,
    /// The probe hit its deadline.
    Timeout,
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FetchSchedule;
    use std::time::Duration;

    fn snap() -> RepoSnapshot {
        RepoSnapshot::stub("/r/a")
    }

    fn tracked(sync: Option<AheadBehind>) -> RepoSnapshot {
        let mut s = snap();
        s.upstream = Some(Upstream {
            remote: "origin".into(),
            remote_ref: "origin/main".into(),
            sync,
            last_fetch: None,
        });
        s
    }

    #[test]
    fn no_upstream_is_not_rendered_as_in_sync() {
        assert_eq!(snap().status_line(), "-");
        assert_eq!(tracked(Some(AheadBehind { ahead: 0, behind: 0 })).status_line(), "");
    }

    #[test]
    fn a_gone_tracking_ref_is_rendered_as_unknown() {
        assert_eq!(tracked(None).status_line(), "\u{2191}? \u{2193}?");
    }

    #[test]
    fn counts_render_in_legend_order() {
        let mut s = tracked(Some(AheadBehind { ahead: 3, behind: 7 }));
        s.work = WorkTree { staged: 1, modified: 2, untracked: 4, conflicted: 1 };
        s.stashes = 2;
        assert_eq!(s.status_line(), "\u{2191}3 \u{2193}7 \u{25cf}2 +1 ?4 \u{00d7}1 \u{2691}2");
    }

    #[test]
    fn a_worktree_does_not_show_the_stack_it_shares() {
        let mut s = tracked(Some(AheadBehind { ahead: 0, behind: 0 }));
        s.stashes = 2;
        s.kind = RepoKind::Worktree { main: RepoId::from_canonical("/r/main") };
        assert_eq!(s.status_line(), "");
        assert_eq!(s.own_stashes(), 0);
        assert_eq!(s.stashes, 2, "the stack itself is still there to pop from");
    }

    #[test]
    fn bare_repositories_do_not_claim_a_missing_upstream() {
        let mut s = snap();
        s.kind = RepoKind::Bare;
        assert_eq!(s.status_line(), "bare");
    }

    #[test]
    fn a_bare_repository_that_does_track_something_still_reports_it() {
        let mut s = tracked(Some(AheadBehind { ahead: 3, behind: 0 }));
        s.kind = RepoKind::Bare;
        assert_eq!(s.status_line(), "bare \u{2191}3");
    }

    #[test]
    fn timeout_and_in_progress_are_visible() {
        let mut s = snap();
        s.outcome = ProbeOutcome::Timeout;
        assert!(s.status_line().contains("[timeout]"));
        let mut s = snap();
        s.op = Some(InProgress::Rebase);
        assert!(s.status_line().contains("[rebase]"));
    }

    #[test]
    fn a_failed_probe_leaves_no_head_to_read() {
        let id = RepoId::from_canonical("/r/a");
        for outcome in [ProbeOutcome::Timeout, ProbeOutcome::Error("boom".into())] {
            let s =
                RepoSnapshot::failed(id.clone(), RepoKind::Normal, SystemTime::UNIX_EPOCH, outcome);
            assert_eq!(s.head, None, "a failed probe reads as {:?}", s.head);
            assert_eq!(s.branch(), None);
        }
    }

    #[test]
    fn no_remote_and_opted_out_are_different_states() {
        assert_eq!(snap().fetch_status(), FetchStatus::NoRemote);
        let mut s = snap();
        s.remotes = vec![Remote { name: "origin".into(), host: None, web: None }];
        assert_eq!(s.fetch_status(), FetchStatus::Off);
    }

    #[test]
    fn a_healthy_schedule_reports_the_newest_fetch_by_anyone() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(500);
        let mut s = tracked(Some(AheadBehind { ahead: 0, behind: 0 }));
        s.fetch.schedule = FetchSchedule::Due(SystemTime::UNIX_EPOCH);
        assert_eq!(s.fetch_status(), FetchStatus::Never);

        s.fetch.last_success = Some(at);
        assert_eq!(s.fetch_status(), FetchStatus::Fetched { at });

        let newer = at + Duration::from_secs(60);
        s.upstream.as_mut().unwrap().last_fetch = Some(newer);
        assert_eq!(s.fetch_status(), FetchStatus::Fetched { at: newer });
    }

    #[test]
    fn only_the_states_a_user_can_act_on_are_problems() {
        assert!(!FetchStatus::NoRemote.is_problem());
        assert!(!FetchStatus::Off.is_problem());
        assert!(!FetchStatus::Never.is_problem());
        assert!(!FetchStatus::Fetched { at: SystemTime::UNIX_EPOCH }.is_problem());
        assert!(FetchStatus::Quarantined { reason: "boom".into() }.is_problem());
        assert!(FetchStatus::BackingOff { until: SystemTime::UNIX_EPOCH, failures: 2 }.is_problem());
    }
}
