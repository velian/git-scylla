//! Executing one job: the step loop, compensation, and `head_before`.
//!
//! Everything here goes through `crates/exec`, so every spawned `git` inherits
//! the hardened environment, its own process group and a deadline.

use git_scylla_core::{Action, JobState, LogLine, Oid, Pass, Step, StepRun, StepState};
use git_scylla_exec::{GitCommand, Stop};
use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// What running a job produced.
pub struct JobOutcome {
    pub state: JobState,
    pub steps: Vec<StepRun>,
    pub log: Vec<LogLine>,
    pub head_before: Option<Oid>,
    /// Where the job left `HEAD`. Read after the steps, for the same reason
    /// `head_before` is read before them.
    pub head_after: Option<Oid>,
}

/// Run every step of `action` against `repo`.
pub async fn run_job(
    repo: &Path,
    action: &Action,
    per_step_timeout: Duration,
    cancel: &CancellationToken,
    extra_env: &[(OsString, OsString)],
) -> JobOutcome {
    let mut log: Vec<LogLine> = Vec::new();

    // Before anything mutates. This one value is what makes undo real.
    let head_before =
        if action.is_mutating() { head_of(repo, cancel, extra_env).await } else { None };

    let steps = action.steps();
    let mut runs: Vec<StepRun> = Vec::new();
    let mut failure: Option<JobState> = None;
    // The part of the forward pass that got far enough to owe a cleanup.
    let mut completed: Vec<Completed<'_>> = Vec::new();

    for step in &steps {
        if failure.is_some() {
            // An earlier step failed. `NotRun` rather than `Cancelled`: the
            // distinction is why StepState exists separately from JobState.
            runs.push(StepRun {
                step: step.clone(),
                pass: Pass::Forward,
                state: StepState::NotRun,
                log: log.len()..log.len(),
            });
            continue;
        }
        let before = match &step.compensate_if_moved {
            Some(reference) => Some(ref_at(repo, reference, extra_env).await),
            None => None,
        };
        let (state, range) =
            run_step(repo, step, per_step_timeout, cancel, extra_env, &mut log).await;
        let failed = !matches!(state, StepState::Ok);
        runs.push(StepRun {
            step: step.clone(),
            pass: Pass::Forward,
            state: state.clone(),
            log: range,
        });
        if failed {
            failure = Some(match state {
                StepState::Cancelled => JobState::Cancelled,
                StepState::Failed { code } => JobState::Failed { code },
                // A timeout has no exit code; treat it as a failure with code -1.
                _ => JobState::Failed { code: -1 },
            });
        } else {
            let owed = match (&step.compensate_if_moved, before) {
                (None, _) => Owed::Yes,
                (Some(reference), Some(Ok(before))) => {
                    match ref_at(repo, reference, extra_env).await {
                        Ok(after) if after == before => Owed::Unmoved,
                        Ok(_) => Owed::Yes,
                        Err(()) => Owed::Unknown,
                    }
                }
                (Some(_), _) => Owed::Unknown,
            };
            completed.push(Completed { step, owed });
        }
    }

    // Runs after the forward pass regardless of outcome, and outside the loop
    // so the transcript lists every forward step first, then cleanup.
    let before_cleanup = runs.len();
    compensate(repo, &completed, per_step_timeout, extra_env, &mut log, &mut runs).await;

    // A cleanup that failed makes the job failed, even if every forward step
    // succeeded.
    if failure.is_none() {
        failure = runs[before_cleanup..].iter().find_map(|r| match r.state {
            StepState::Failed { code } => Some(JobState::Failed { code }),
            _ => None,
        });
    }

    let state = failure.unwrap_or(JobState::Ok);
    // Only when mutating and successful: a `Fetch` can't move HEAD, and there's
    // no point paying for a `rev-parse` on every non-mutating job.
    let head_after = if action.is_mutating() && state == JobState::Ok {
        head_of(repo, cancel, extra_env).await
    } else {
        None
    };
    JobOutcome { state, steps: runs, log, head_before, head_after }
}

async fn run_step(
    repo: &Path,
    step: &Step,
    timeout: Duration,
    cancel: &CancellationToken,
    extra_env: &[(OsString, OsString)],
    log: &mut Vec<LogLine>,
) -> (StepState, std::ops::Range<usize>) {
    let start = log.len();
    let cmd = GitCommand::new(repo).args(&step.argv).cancel_with(cancel.clone()).envs(extra_env);
    match cmd.run(Instant::now() + timeout).await {
        Ok(out) => {
            log.extend(out.log);
            let state = match out.stop {
                Stop::Cancelled => StepState::Cancelled,
                Stop::TimedOut => StepState::Failed { code: -1 },
                Stop::Exited => match out.code {
                    Some(0) => StepState::Ok,
                    Some(code) => StepState::Failed { code },
                    None => StepState::Failed { code: -1 },
                },
            };
            (state, start..log.len())
        }
        Err(e) => {
            // git could not be started at all. Recorded in the transcript, or
            // the job would fail with nothing to read.
            log.push(LogLine::notice(e.to_string()));
            (StepState::Failed { code: -1 }, start..log.len())
        }
    }
}

/// A forward step that completed, and whether its compensation is owed.
struct Completed<'a> {
    step: &'a Step,
    owed: Owed,
}

/// Whether a step that completed left anything for the cleanup pass to undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owed {
    Yes,
    /// The step left its `compensate_if_moved` ref where it found it: it did
    /// nothing, so there is nothing to put back.
    Unmoved,
    /// The ref could not be read on one side of the step, so whether it
    /// moved is unknown.
    Unknown,
}

/// Run the compensating commands of `completed`, newest first.
///
/// Not cancellable: a cancelled cleanup would leave exactly the half-finished
/// state it exists to prevent.
///
/// Stops at the first failure, marking the rest `NotRun`: each compensation
/// assumes the earlier ones succeeded, so continuing could apply changes
/// against the wrong state.
///
/// A compensation that is not owed is not run, and does not stop the ones
/// behind it: the step it would undo changed nothing. One whose debt is
/// unknown is not run either, and counts as failed. Popping a stash the sync
/// may not have made would apply someone else's work to this branch, while
/// leaving a stash the sync did make costs the user only a `stash pop` — and
/// the failure is what tells them to run it.
async fn compensate(
    repo: &Path,
    completed: &[Completed<'_>],
    timeout: Duration,
    extra_env: &[(OsString, OsString)],
    log: &mut Vec<LogLine>,
    runs: &mut Vec<StepRun>,
) {
    let mut stopped = false;
    for &Completed { step, owed } in completed.iter().rev() {
        let Some(argv) = &step.compensate else { continue };
        if stopped {
            runs.push(StepRun {
                step: step.clone(),
                pass: Pass::Cleanup,
                state: StepState::NotRun,
                log: log.len()..log.len(),
            });
            continue;
        }
        let start = log.len();
        let moved = step.compensate_if_moved.as_deref().unwrap_or_default();
        match owed {
            Owed::Yes => {}
            Owed::Unmoved => {
                log.push(LogLine::notice(format!(
                    "cleanup: nothing to put back, git {} left {moved} where it was; \
                     not running git {}",
                    step.argv.join(" "),
                    argv.join(" ")
                )));
                runs.push(StepRun {
                    step: step.clone(),
                    pass: Pass::Cleanup,
                    state: StepState::NotRun,
                    log: start..log.len(),
                });
                continue;
            }
            Owed::Unknown => {
                log.push(LogLine::notice(format!(
                    "cleanup: could not read {moved} around git {}, so whether it did \
                     anything is unknown; not running git {}",
                    step.argv.join(" "),
                    argv.join(" ")
                )));
                stopped = true;
                runs.push(StepRun {
                    step: step.clone(),
                    pass: Pass::Cleanup,
                    state: StepState::Failed { code: -1 },
                    log: start..log.len(),
                });
                continue;
            }
        }
        log.push(LogLine::notice(format!("cleanup: git {}", argv.join(" "))));
        let cmd = GitCommand::new(repo).args(argv).envs(extra_env);
        let state = match cmd.run(Instant::now() + timeout).await {
            Ok(out) => {
                let ok = out.success();
                let code = out.code.unwrap_or(-1);
                log.extend(out.log);
                if ok {
                    StepState::Ok
                } else {
                    StepState::Failed { code }
                }
            }
            Err(e) => {
                log.push(LogLine::notice(e.to_string()));
                StepState::Failed { code: -1 }
            }
        };
        stopped = !matches!(state, StepState::Ok);
        runs.push(StepRun {
            step: step.clone(),
            pass: Pass::Cleanup,
            state,
            log: start..log.len(),
        });
    }
}

/// Where `reference` points: `Ok(None)` when it does not exist, `Err` when
/// that could not be told.
///
/// Not cancellable, unlike `head_of`. This read decides whether a cleanup is
/// owed, and a cancel landing between a `stash push` and the read after it
/// would otherwise leave the user's work on the stash for no reason.
///
/// A ref that moved to the oid it already had reads as unmoved. Git does that
/// for a stash identical to the one on top — same tree, parents and second —
/// and the work then stays on the stash rather than being popped, which loses
/// nothing.
async fn ref_at(
    repo: &Path,
    reference: &str,
    extra_env: &[(OsString, OsString)],
) -> Result<Option<Oid>, ()> {
    let cmd =
        GitCommand::new(repo).args(["rev-parse", "-q", "--verify", reference]).envs(extra_env);
    let out = cmd.capture(Instant::now() + Duration::from_secs(5)).await.map_err(|_| ())?;
    match out.code {
        Some(0) => {
            Oid::parse(String::from_utf8_lossy(&out.stdout).trim()).map(Some).map_err(|_| ())
        }
        // `--verify -q` exits 1, silently, for a ref that does not exist.
        Some(1) => Ok(None),
        _ => Err(()),
    }
}

/// `HEAD` as an oid, or `None` for an unborn branch.
///
/// `--verify` so an unborn `HEAD` exits non-zero instead of printing the string
/// `HEAD`, which would then be stored as a fake oid and offered as an undo
/// target.
async fn head_of(
    repo: &Path,
    cancel: &CancellationToken,
    extra_env: &[(OsString, OsString)],
) -> Option<Oid> {
    let cmd = GitCommand::new(repo)
        .args(["rev-parse", "--verify", "HEAD"])
        .cancel_with(cancel.clone())
        .envs(extra_env);
    // Short deadline: a local ref lookup that can't finish in 5s means bigger
    // problems, and shouldn't eat into the job's own deadline.
    let out = cmd.capture(Instant::now() + Duration::from_secs(5)).await.ok()?;
    if !out.success() {
        return None;
    }
    Oid::parse(String::from_utf8_lossy(&out.stdout).trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_scylla_testkit::{git, hermetic_env};

    /// A repository with work stashed and `HEAD` on `main`, standing in for the
    /// state a sync's forward pass leaves behind.
    fn stashed_repo(dir: &Path) -> std::path::PathBuf {
        let repo = dir.join("r");
        std::fs::create_dir_all(&repo).unwrap();
        git(dir, &["init", "-b", "main", "r"]);
        std::fs::write(repo.join("a.txt"), "committed\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-m", "c1"]);
        std::fs::write(repo.join("a.txt"), "work in progress\n").unwrap();
        git(&repo, &["stash", "push"]);
        repo
    }

    fn steps(back_to: &str) -> Vec<Step> {
        vec![
            Step::with_compensation(
                vec!["stash".into(), "push".into()],
                vec!["stash".into(), "pop".into()],
            )
            .if_moved("refs/stash"),
            Step::with_compensation(
                vec!["checkout".into(), "main".into()],
                vec!["checkout".into(), back_to.into()],
            ),
        ]
    }

    fn owed(steps: &[Step]) -> Vec<Completed<'_>> {
        steps.iter().map(|step| Completed { step, owed: Owed::Yes }).collect()
    }

    fn stash_count(repo: &Path) -> usize {
        git(repo, &["stash", "list"]).lines().count()
    }

    #[tokio::test]
    async fn a_failed_cleanup_stops_the_ones_behind_it() {
        // Reverse order: if the switch back fails, popping would apply the
        // user's work to the wrong branch.
        let tmp = tempfile::tempdir().unwrap();
        let repo = stashed_repo(tmp.path());
        assert_eq!(stash_count(&repo), 1);

        let mut log = Vec::new();
        let mut runs = Vec::new();
        compensate(
            &repo,
            &owed(&steps("no-such-branch")),
            Duration::from_secs(10),
            &hermetic_env(),
            &mut log,
            &mut runs,
        )
        .await;

        assert_eq!(runs.len(), 2);
        assert!(matches!(runs[0].state, StepState::Failed { .. }), "{:?}", runs[0].state);
        assert_eq!(runs[1].state, StepState::NotRun, "the pop ran after the switch failed");
        assert_eq!(stash_count(&repo), 1, "the work was applied to the wrong branch");
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "committed\n");
    }

    #[tokio::test]
    async fn a_clean_cleanup_runs_all_of_them_newest_first() {
        // The positive control: without it the test above would pass on a
        // `compensate` that never ran anything at all.
        let tmp = tempfile::tempdir().unwrap();
        let repo = stashed_repo(tmp.path());

        let mut log = Vec::new();
        let mut runs = Vec::new();
        compensate(
            &repo,
            &owed(&steps("main")),
            Duration::from_secs(10),
            &hermetic_env(),
            &mut log,
            &mut runs,
        )
        .await;

        assert!(runs.iter().all(|r| r.state == StepState::Ok), "{runs:#?}");
        assert_eq!(stash_count(&repo), 0);
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "work in progress\n");
    }

    #[tokio::test]
    async fn a_pop_nobody_can_vouch_for_is_not_run_and_fails_the_cleanup() {
        // The stash ref could not be read around the push, so the entry on
        // top may be the user's rather than the sync's.
        let tmp = tempfile::tempdir().unwrap();
        let repo = stashed_repo(tmp.path());
        let steps = steps("main");
        let completed = [
            Completed { step: &steps[0], owed: Owed::Unknown },
            Completed { step: &steps[1], owed: Owed::Yes },
        ];

        let mut log = Vec::new();
        let mut runs = Vec::new();
        compensate(
            &repo,
            &completed,
            Duration::from_secs(10),
            &hermetic_env(),
            &mut log,
            &mut runs,
        )
        .await;

        assert_eq!(runs[0].state, StepState::Ok, "the switch back is still owed");
        assert!(matches!(runs[1].state, StepState::Failed { .. }), "{:?}", runs[1].state);
        assert_eq!(stash_count(&repo), 1, "a stash of unknown origin was popped");
        assert!(log.iter().any(|l| l.text.contains("could not read refs/stash")), "{log:#?}");
    }
}
