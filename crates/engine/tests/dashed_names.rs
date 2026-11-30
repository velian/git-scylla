//! A name the user typed that starts with a dash is refused.
//!
//! Revisions, branch names, start points and remote names go into `git`'s
//! argument list as they are, and one that begins with `-` is read as an
//! option: a branch named `-D` from `main` deletes `main`. Running arbitrary
//! commands is what the custom action is for, behind its own acknowledgement;
//! the named actions must not be a second way to do it.

use git_scylla_core::{Action, RepoSnapshot, SkipReason};
use git_scylla_engine::{plan, resolve, Plan, Policy, RefAnswers, Selection};
use std::time::SystemTime;

const NOW: SystemTime = SystemTime::UNIX_EPOCH;

fn repo(name: &str) -> RepoSnapshot {
    RepoSnapshot::stub(format!("/work/{name}"))
}

/// Plan and resolve, with every ref question answered "don't know".
///
/// An unknown answer lets a checkout through, so a row that is skipped here
/// was skipped for its name and not for a missing ref.
fn planned(action: Action, snaps: &[RepoSnapshot]) -> Plan {
    let t = plan(&action, snaps, &Selection::All, NOW, &Policy::default(), true);
    let mut answers = RefAnswers::new();
    for s in snaps {
        answers.insert(s.id.clone(), Ok(git_scylla_probe::RefAnswer::Exists(None)));
    }
    resolve(t, snaps, &answers)
}

/// The one row a single-repository plan has, as eligible or skipped.
fn outcome(p: &Plan) -> Result<&Action, &SkipReason> {
    match (p.eligible.as_slice(), p.skipped.as_slice()) {
        ([(_, a)], []) => Ok(a),
        ([], [(_, why)]) => Err(why),
        other => panic!("expected exactly one row, got {other:?}"),
    }
}

#[test]
fn a_branch_named_like_an_option_is_skipped_and_the_reason_names_it() {
    let p =
        planned(Action::Branch { name: "-D".into(), from: Some("main".into()) }, &[repo("api")]);
    let why = outcome(&p).expect_err("`git branch -D main` would delete main");
    assert_eq!(*why, SkipReason::LooksLikeAnOption("-D".into()));
    assert!(why.to_string().contains("-D"), "{why}");
}

fn with_remote(name: &str, remote: &str) -> RepoSnapshot {
    let mut s = repo(name);
    s.remotes = vec![git_scylla_core::Remote { name: remote.into(), host: None, web: None }];
    s
}

fn skipped_for(action: Action, snap: RepoSnapshot, name: &str) {
    let p = planned(action.clone(), &[snap]);
    assert_eq!(
        outcome(&p),
        Err(&SkipReason::LooksLikeAnOption(name.into())),
        "{action:?} should have been refused for {name}"
    );
}

#[test]
fn a_checkout_revision_like_an_option_is_skipped() {
    skipped_for(Action::Checkout { rev: "-f".into(), create: false }, repo("api"), "-f");
    skipped_for(Action::Checkout { rev: "--orphan".into(), create: true }, repo("api"), "--orphan");
}

#[test]
fn a_branch_start_point_like_an_option_is_skipped() {
    skipped_for(
        Action::Branch { name: "topic".into(), from: Some("-D".into()) },
        repo("api"),
        "-D",
    );
}

/// Git will not make a remote with such a name, but a hand-edited config can
/// have one, and the push names whichever remote this repository has.
#[test]
fn a_push_to_a_remote_named_like_an_option_is_skipped() {
    skipped_for(
        Action::Push { set_upstream: Some("--mirror".into()), force_with_lease: false },
        with_remote("api", "--mirror"),
        "--mirror",
    );
}

#[test]
fn a_dev_tag_pushed_to_a_remote_named_like_an_option_is_skipped() {
    skipped_for(
        Action::DevTag {
            channel: "dev".into(),
            bump: git_scylla_core::version::Bump::Minor,
            name: None,
            push: Some("--mirror".into()),
        },
        with_remote("api", "--mirror"),
        "--mirror",
    );
}

/// `{repo}` is a directory name, and nothing stops a directory being called
/// `-D`. The template passes; what it renders to here does not.
#[test]
fn a_placeholder_cannot_render_a_name_like_an_option() {
    let snaps = [repo("api"), repo("-D")];
    let p = planned(Action::Branch { name: "{repo}".into(), from: Some("main".into()) }, &snaps);
    assert_eq!(
        p.eligible,
        [(snaps[0].id.clone(), Action::Branch { name: "api".into(), from: Some("main".into()) })]
    );
    assert_eq!(p.skipped, [(snaps[1].id.clone(), SkipReason::LooksLikeAnOption("-D".into()))]);

    skipped_for(Action::Checkout { rev: "{repo}".into(), create: true }, repo("-f"), "-f");
}

#[test]
fn a_dash_alone_still_checks_out_the_previous_branch() {
    let p = planned(Action::Checkout { rev: "-".into(), create: false }, &[repo("api")]);
    assert_eq!(outcome(&p), Ok(&Action::Checkout { rev: "-".into(), create: false }));
}

/// The custom action's argument list is the user's own, and they acknowledged
/// it as such before it runs.
#[test]
fn a_custom_command_may_pass_options() {
    let custom = Action::Custom {
        args: vec!["branch".into(), "-D".into(), "main".into()],
        network: false,
        mutating: true,
    };
    let p = planned(custom.clone(), &[repo("api")]);
    assert_eq!(outcome(&p), Ok(&custom));
}
