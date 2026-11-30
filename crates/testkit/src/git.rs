use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, thiserror::Error)]
#[error("git {args:?} in {cwd} failed ({code}): {stderr}")]
pub struct GitError {
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub code: i32,
    pub stderr: String,
}

/// A `git` invoker with environment and config pinned for byte-reproducible
/// fixtures across machines and runs.
pub struct Git {
    home: PathBuf,
}

const DATE: &str = "2024-01-01T00:00:00+00:00";

/// The `HOME` of a test that has none of its own.
///
/// A path under a file can never exist, so git finds nothing there and
/// anything that tries to write there fails loudly. Git treats a missing
/// `~/.config/git/ignore` and a path that is not a directory alike: silently.
const NO_HOME: &str = "/dev/null/home";

impl Git {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    /// The environment every invocation runs with.
    ///
    /// Kept apart from the `-c` options in [`Git::run`] because code under
    /// test is handed this half too. The options would override things a test
    /// is about — `core.hooksPath` would stop a commit's hook from running.
    fn env(&self) -> Vec<(OsString, OsString)> {
        let mut env: Vec<(OsString, OsString)> = [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_SYSTEM", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_AUTHOR_NAME", "Fixture"),
            ("GIT_AUTHOR_EMAIL", "fixture@example.invalid"),
            ("GIT_COMMITTER_NAME", "Fixture"),
            ("GIT_COMMITTER_EMAIL", "fixture@example.invalid"),
            ("GIT_AUTHOR_DATE", DATE),
            ("GIT_COMMITTER_DATE", DATE),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("LC_ALL", "C"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        env.push(("HOME".into(), self.home.clone().into()));
        env
    }

    pub fn run(&self, cwd: &Path, args: &[&str]) -> Result<String, GitError> {
        let mut cmd = Command::new("git");
        cmd.args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "gc.auto=0",
            "-c",
            "advice.detachedHead=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .current_dir(cwd)
        .envs(self.env());

        let out = cmd.output().map_err(|e| GitError {
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: cwd.to_path_buf(),
            code: -1,
            stderr: e.to_string(),
        })?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(GitError {
                args: args.iter().map(|s| s.to_string()).collect(),
                cwd: cwd.to_path_buf(),
                code: out.status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            })
        }
    }

    /// Succeeds only if `args` fails.
    pub fn run_expect_failure(&self, cwd: &Path, args: &[&str]) -> Result<(), GitError> {
        match self.run(cwd, args) {
            Ok(_) => Err(GitError {
                args: args.iter().map(|s| s.to_string()).collect(),
                cwd: cwd.to_path_buf(),
                code: 0,
                stderr: "expected this to fail, but it succeeded".into(),
            }),
            Err(_) => Ok(()),
        }
    }
}

/// Run `git` in `cwd` as a fixture would, and return its trimmed stdout.
///
/// For tests that build a few repositories by hand rather than a whole
/// [`FixtureSet`](crate::FixtureSet). A failure panics with git's own stderr,
/// since a fixture that did not build leaves nothing worth asserting on.
pub fn git(cwd: &Path, args: &[&str]) -> String {
    try_git(cwd, args).unwrap_or_else(|e| panic!("{e}"))
}

/// [`git`] for a command whose failure is the point: a merge that has to
/// conflict, or one the test asserts on in its own words.
pub fn try_git(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
    Git::new(NO_HOME).run(cwd, args)
}

/// The environment [`git`] runs with, for code under test that spawns `git`
/// itself — an engine's `extra_env`.
///
/// The same list on both sides, so the commands a test makes its repositories
/// with and the commands the engine runs in them see the same git: the same
/// absent configuration, the same identity.
pub fn hermetic_env() -> Vec<(OsString, OsString)> {
    Git::new(NO_HOME).env()
}
