//! The command surface, driven through Tauri's mock runtime — a real invoke
//! path, serialization included, with no window. Asserts that each command
//! reaches the engine and its result crosses the boundary intact; what the
//! engine decides is `crates/engine`'s own test suite.

use git_scylla_core::{Action, BatchId, BatchSummary, PullMode};
use git_scylla_desktop_lib::{command_handler, events::UiEvent, state::App};
use git_scylla_engine::{Config, Engine, Selection};
use git_scylla_testkit::git;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use tauri::test::{mock_builder, MockRuntime};
use tauri::{Manager, WebviewWindow};

fn repos(dir: &Path, n: usize) -> PathBuf {
    let root = dir.join("repos");
    std::fs::create_dir_all(&root).unwrap();
    for i in 0..n {
        let repo = root.join(format!("r{i}"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main", "."]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-m", "c1"]);
    }
    root.canonicalize().unwrap()
}

struct StateDir {
    _dir: tempfile::TempDir,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl StateDir {
    fn new() -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("GIT_SCYLLA_STATE_DIR", dir.path());
        Self { _dir: dir, _lock: lock }
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        std::env::remove_var("GIT_SCYLLA_STATE_DIR");
    }
}

fn app() -> WebviewWindow<tauri::test::MockRuntime> {
    app_with(Default::default())
}

fn app_with(
    config: git_scylla_desktop_lib::config::Config,
) -> WebviewWindow<tauri::test::MockRuntime> {
    mock_app(Config::default(), config).1
}

/// The app itself as well as its window, for a test that has to run its
/// event loop.
fn mock_app(
    engine: Config,
    config: git_scylla_desktop_lib::config::Config,
) -> (tauri::App<MockRuntime>, WebviewWindow<MockRuntime>) {
    let mut context = tauri::generate_context!();
    // The window is made here, not by the event loop starting from the
    // configuration, so that it exists for a test that never runs the loop.
    context.config_mut().app.windows.clear();
    let app = mock_builder().invoke_handler(command_handler!()).build(context).expect("mock app");
    let engine = tauri::async_runtime::block_on(async { Engine::start(engine) });
    let state = App::new(engine, config);
    // Wired the way `run()` wires it, so the watcher's index is kept current.
    let (handle, watcher) = (state.engine.clone(), std::sync::Arc::clone(&state.watcher));
    app.manage(state);
    git_scylla_desktop_lib::watch::follow_working_set(handle, watcher);
    let window =
        tauri::WebviewWindowBuilder::new(&app, "main", Default::default()).build().unwrap();
    (app, window)
}

/// Quit the way a person does: the last window goes, and the app's own
/// event handler sees the exit through. Returns once the event loop has, with
/// how long quitting took from the loop running.
///
/// Timed from `Ready` because the loop starting is not part of quitting:
/// on macOS it brings up AppKit, which a test binary pays for on its first
/// loop by registering with LaunchServices and reading every file beside it
/// in `target/debug/deps`. That is seconds under load, and the real app has
/// paid it long before anyone quits.
fn quit(app: tauri::App<MockRuntime>) -> std::time::Duration {
    let running = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = std::rc::Rc::clone(&running);
    app.run(move |handle, event| {
        // The window can only be closed once the loop is running, or the mock
        // runtime removes it without telling anyone.
        if let tauri::RunEvent::Ready = event {
            seen.set(Some(std::time::Instant::now()));
            handle.get_webview_window("main").unwrap().destroy().unwrap();
        }
        git_scylla_desktop_lib::on_run_event(handle, event);
    });
    running.get().expect("the event loop never ran").elapsed()
}

fn eventually<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if let Some(v) = f() {
            return v;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

fn call(
    window: &WebviewWindow<tauri::test::MockRuntime>,
    cmd: &str,
    body: Value,
) -> Result<Value, Value> {
    let request = tauri::webview::InvokeRequest {
        cmd: cmd.into(),
        callback: tauri::ipc::CallbackFn(0),
        error: tauri::ipc::CallbackFn(1),
        url: if cfg!(any(windows, target_os = "android")) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        }
        .parse()
        .unwrap(),
        body: tauri::ipc::InvokeBody::Json(body),
        headers: Default::default(),
        invoke_key: tauri::test::INVOKE_KEY.to_string(),
    };
    match tauri::test::get_ipc_response(window, request) {
        Ok(body) => Ok(body.deserialize::<Value>().unwrap()),
        Err(value) => Err(value),
    }
}

#[test]
fn every_command_reaches_the_engine_and_its_result_crosses_intact() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 3);
    let window = app();

    let snaps = call(&window, "get_snapshot", json!({})).expect("get_snapshot");
    assert_eq!(snaps.as_array().unwrap().len(), 0);

    let scan = call(&window, "start_scan", json!({ "roots": [root], "nested": false }))
        .expect("start_scan");
    assert!(scan.is_u64(), "ScanId should be transparent on the wire: {scan}");

    let snaps = eventually("3 repositories to be probed", || {
        let snaps = call(&window, "get_snapshot", json!({})).expect("get_snapshot");
        (snaps.as_array().unwrap().len() == 3).then_some(snaps)
    });

    let first = &snaps[0];
    for key in ["id", "path", "kind", "head", "upstream", "remotes", "work", "fetch", "outcome"] {
        assert!(first.get(key).is_some(), "missing {key} in {first}");
    }
    assert_eq!(first["head"]["type"], "Branch");
    assert!(first["probed_at"].is_i64(), "timestamps are millis, not a {{secs,nanos}} map");

    let sheet = call(
        &window,
        "plan",
        json!({
            "action": Action::Pull { mode: PullMode::FfOnly },
            "selection": Selection::All,
        }),
    )
    .expect("plan");
    let plan = &sheet["plan"];
    assert_eq!(plan["skipped"].as_array().unwrap().len(), 3, "no upstreams, so all skipped");
    assert_eq!(plan["eligible"].as_array().unwrap().len(), 0);
    assert_eq!(plan["considered"], 3);

    let view = &sheet["view"];
    assert_eq!(view["headline"], "Pull 3 repos (ff-only)");
    assert_eq!(view["confirm_label"], serde_json::Value::Null);
    assert_eq!(view["empty_note"], "Nothing to do: no repository in the selection is eligible.");
    assert_eq!(view["skips"][0]["detail"], "no upstream configured");
    assert_eq!(view["skips"][0]["repos"].as_array().unwrap().len(), 3, "expandable to the list");

    let sheet = call(
        &window,
        "plan",
        json!({
            "action": Action::Fetch { prune: false, tags: false },
            "selection": { "type": "Filter", "value": "branch:main" },
        }),
    )
    .expect("plan with a filter");
    assert_eq!(sheet["plan"]["considered"], 3);

    call(&window, "refresh_repo", json!({ "id": first["id"] })).expect("refresh_repo");
    call(&window, "cancel_scan", json!({ "id": scan })).expect("cancel_scan");
}

#[test]
fn a_batch_runs_through_the_bridge_and_its_transcript_comes_back() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 2);
    let window = app();
    call(&window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();
    let snaps = eventually("2 repositories to be probed", || {
        let snaps = call(&window, "get_snapshot", json!({})).unwrap();
        (snaps.as_array().unwrap().len() == 2).then_some(snaps)
    });

    let action =
        Action::Commit { message: "from the bridge".into(), stage_all: true, no_verify: false };
    std::fs::write(tmp.path().join("repos/r0/new.txt"), "x\n").unwrap();
    let r0 = snaps
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["path"].as_str().unwrap().ends_with("r0"))
        .unwrap();
    call(&window, "refresh_repo", json!({ "id": r0["id"] })).expect("refresh_repo");

    let sheet = eventually("one repository to become committable", || {
        let sheet = call(&window, "plan", json!({ "action": action, "selection": Selection::All }))
            .unwrap();
        (sheet["plan"]["eligible"].as_array().unwrap().len() == 1).then_some(sheet)
    });
    assert_eq!(sheet["view"]["confirm_label"], "Commit in 1 repo (stage all, including untracked)");

    let batch =
        call(&window, "start_batch", json!({ "plan": sheet["plan"] })).expect("start_batch");
    assert!(batch.is_u64(), "BatchId is transparent on the wire: {batch}");

    let log = eventually("the job transcript", || {
        for id in 1..=2 {
            let log = call(&window, "job_log", json!({ "id": id })).expect("job_log");
            if !log.as_array().unwrap().is_empty() {
                return Some(log);
            }
        }
        None
    });
    let line = &log.as_array().unwrap()[0];
    assert!(line.get("at").is_some_and(|v| v.is_i64()));
    assert!(line.get("stream").is_some());
    assert!(line.get("text").is_some());

    call(&window, "cancel_batch", json!({ "id": batch })).expect("cancel_batch");
}

#[test]
fn a_batch_can_be_asked_whether_it_finished_and_answers_with_its_line() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 3);
    let window = app();
    call(&window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();
    eventually("3 repositories to be probed", || {
        let snaps = call(&window, "get_snapshot", json!({})).unwrap();
        (snaps.as_array().unwrap().len() == 3).then_some(())
    });

    // No upstreams, so every row is a skip and the batch finishes as it starts.
    let action = Action::Pull { mode: PullMode::FfOnly };
    let sheet =
        call(&window, "plan", json!({ "action": action, "selection": Selection::All })).unwrap();
    let batch = call(&window, "start_batch", json!({ "plan": sheet["plan"] })).unwrap();

    let status = call(&window, "batch_status", json!({ "id": batch })).expect("batch_status");
    assert_eq!(status["type"], "Finished", "{status}");
    assert_eq!(status["value"]["summary"]["skipped"], 3);
    assert!(status["value"]["line"].as_str().unwrap().starts_with("3 skipped"), "{status}");

    let status = call(&window, "batch_status", json!({ "id": 999 })).expect("batch_status");
    assert_eq!(status, json!({ "type": "Unknown" }));
}

#[test]
fn a_failure_crosses_as_kind_and_message_not_a_debug_string() {
    let tmp = tempfile::tempdir().unwrap();
    repos(tmp.path(), 1);
    let window = app();

    let err = call(
        &window,
        "plan",
        json!({
            "action": Action::Fetch { prune: false, tags: false },
            "selection": { "type": "Filter", "value": "brunch:main" },
        }),
    )
    .expect_err("a bad filter must not become an empty selection");
    let text = err.to_string();
    assert!(text.contains("unknown key"), "the reason should survive the trip: {text}");

    let structured = serde_json::to_value(git_scylla_desktop_lib::BridgeError::new(
        git_scylla_desktop_lib::ErrorKind::EngineStopped,
        "the engine has stopped",
    ))
    .unwrap();
    assert_eq!(structured, json!({ "kind": "EngineStopped", "message": "the engine has stopped" }));
}

#[test]
fn the_command_list_shipped_is_the_command_list_tested() {
    let source = include_str!("../src/lib.rs");
    for cmd in [
        "start_scan",
        "cancel_scan",
        "get_snapshot",
        "refresh_repo",
        "plan",
        "start_batch",
        "cancel_batch",
        "batch_status",
        "job_log",
        "pick_root_dir",
    ] {
        assert!(source.contains(&format!("commands::{cmd},")), "{cmd} is not in command_handler!");
    }
}

#[test]
fn roots_persist_across_launches() {
    let _state = StateDir::new();

    let work = tempfile::tempdir().unwrap();
    let root = repos(work.path(), 2);

    {
        let window = app();
        let config = call(&window, "add_root", json!({ "path": root })).expect("add_root");
        assert_eq!(config["roots"].as_array().unwrap().len(), 1);
    }

    let config = git_scylla_desktop_lib::config::load();
    assert_eq!(config.roots, vec![root.clone()]);

    let window = app_with(config.clone());
    let seen = call(&window, "get_config", json!({})).expect("get_config");
    assert_eq!(seen["roots"][0].as_str().unwrap(), root.to_str().unwrap());

    let after = call(&window, "remove_root", json!({ "path": root })).expect("remove_root");
    assert_eq!(after["roots"].as_array().unwrap().len(), 0);
    assert!(git_scylla_desktop_lib::config::load().roots.is_empty(), "the removal persisted");
}

#[test]
fn adding_a_root_inside_an_existing_one_returns_the_unchanged_set() {
    let _state = StateDir::new();
    let work = tempfile::tempdir().unwrap();
    let outer = work.path().canonicalize().unwrap();
    let inner = outer.join("repos");
    std::fs::create_dir_all(&inner).unwrap();

    let window = app();
    let config = call(&window, "add_root", json!({ "path": outer })).unwrap();
    assert_eq!(config["roots"].as_array().unwrap().len(), 1);

    let config = call(&window, "add_root", json!({ "path": inner })).unwrap();
    assert_eq!(config["roots"].as_array().unwrap().len(), 1, "nested root rejected");
    assert_eq!(config["roots"][0].as_str().unwrap(), outer.to_str().unwrap());
}

#[test]
fn rows_carry_the_derived_badge_so_the_frontend_never_computes_one() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 2);
    std::fs::write(root.join("r0/scratch.txt"), "x\n").unwrap();
    let window = app();
    call(&window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();

    let rows = eventually("both rows", || {
        let rows = call(&window, "get_snapshot", json!({})).unwrap();
        (rows.as_array().unwrap().len() == 2).then_some(rows)
    });

    for row in rows.as_array().unwrap() {
        assert!(row["badge"].is_string(), "no badge on the row: {row}");
        assert!(row["badge_rank"].is_u64(), "no sort rank on the row: {row}");
        assert!(row["path"].is_string(), "the snapshot should be flattened in: {row}");
        assert!(row.get("snapshot").is_none(), "flatten failed: {row}");
    }

    let by_name = |n: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["path"].as_str().unwrap().ends_with(n))
            .unwrap()
            .clone()
    };
    assert_eq!(by_name("r0")["badge"], "Dirty");
    assert_eq!(by_name("r1")["badge"], "Clean");
    assert!(
        by_name("r0")["badge_rank"].as_u64() < by_name("r1")["badge_rank"].as_u64(),
        "dirty should outrank clean"
    );
}

#[test]
fn the_filter_box_is_evaluated_by_the_engines_parser() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 3);
    std::fs::write(root.join("r1/scratch.txt"), "x\n").unwrap();
    let window = app();
    call(&window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();
    eventually("three rows", || {
        let rows = call(&window, "get_snapshot", json!({})).unwrap();
        (rows.as_array().unwrap().len() == 3).then_some(())
    });

    let matched = call(&window, "select_repos", json!({ "expr": "dirty" })).expect("select_repos");
    let ids = matched.as_array().unwrap();
    assert_eq!(ids.len(), 1, "exactly the dirty one");
    assert!(ids[0].as_str().unwrap().ends_with("r1"));

    let all = call(&window, "select_repos", json!({ "expr": "branch:main" })).unwrap();
    assert_eq!(all.as_array().unwrap().len(), 3);

    let fuzzy = call(&window, "select_repos", json!({ "expr": "1" })).expect("select_repos");
    let fuzzy_ids = fuzzy.as_array().unwrap();
    assert_eq!(fuzzy_ids.len(), 1);
    assert!(fuzzy_ids[0].as_str().unwrap().ends_with("r1"));

    let err =
        call(&window, "select_repos", json!({ "expr": "brunch:main" })).expect_err("bad expr");
    assert_eq!(err["kind"], "BadSelection", "{err}");
    assert!(err["message"].as_str().unwrap().contains("unknown key"), "{err}");
}

#[test]
fn fetch_now_starts_a_batch_for_exactly_one_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 3);
    let window = app();
    call(&window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();
    let rows = eventually("three rows", || {
        let rows = call(&window, "get_snapshot", json!({})).unwrap();
        (rows.as_array().unwrap().len() == 3).then_some(rows)
    });

    let id = rows.as_array().unwrap()[0]["id"].clone();
    let batch = call(&window, "fetch_now", json!({ "id": id })).expect("fetch_now");
    assert!(batch.is_u64());
}

#[test]
fn asking_for_an_editor_that_is_not_configured_says_so() {
    let _state = StateDir::new();
    let prior = std::env::var("EDITOR").ok();
    std::env::remove_var("EDITOR");

    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 1);
    let window = app();
    let err = call(&window, "hand_off", json!({ "what": "Editor", "path": root.join("r0") }))
        .expect_err("no editor configured");
    assert_eq!(err["kind"], "NotConfigured", "{err}");

    let config = call(&window, "set_editor", json!({ "editor": "TextEdit" })).expect("set_editor");
    assert_eq!(config["editor"], "TextEdit");
    assert_eq!(git_scylla_desktop_lib::config::load().editor.as_deref(), Some("TextEdit"));

    if let Some(v) = prior {
        std::env::set_var("EDITOR", v);
    }
}

#[test]
fn the_terminal_is_configurable_and_says_what_it_would_use() {
    let _state = StateDir::new();

    let window = app();
    let before = call(&window, "resolved_terminal", json!({})).expect("resolved_terminal");
    assert!(before.as_str().is_some_and(|s| !s.is_empty()), "{before}");

    let config = call(&window, "set_terminal", json!({ "terminal": "iTerm" })).expect("set");
    assert_eq!(config["terminal"], "iTerm");
    assert_eq!(git_scylla_desktop_lib::config::load().terminal.as_deref(), Some("iTerm"));
    assert_eq!(call(&window, "resolved_terminal", json!({})).unwrap(), "iTerm");

    let config = call(&window, "set_terminal", json!({ "terminal": null })).expect("clear");
    assert_eq!(config["terminal"], serde_json::Value::Null);
    assert_eq!(call(&window, "resolved_terminal", json!({})).unwrap(), before);

    let config = call(&window, "set_terminal", json!({ "terminal": "   " })).expect("blank");
    assert_eq!(config["terminal"], serde_json::Value::Null);
}

#[test]
fn the_fetch_interval_is_configurable_and_persists() {
    let _state = StateDir::new();
    let window = app();

    let config = call(&window, "get_config", json!({})).expect("get_config");
    assert_eq!(config["fetch_interval_secs"], serde_json::Value::Null, "default is unset");

    let config = call(&window, "set_fetch_interval", json!({ "secs": 300 })).expect("set");
    assert_eq!(config["fetch_interval_secs"], 300);
    assert_eq!(git_scylla_desktop_lib::config::load().fetch_interval_secs, Some(300));

    let config =
        call(&window, "set_fetch_interval", json!({ "secs": Value::Null })).expect("clear");
    assert_eq!(config["fetch_interval_secs"], serde_json::Value::Null);
    assert_eq!(git_scylla_desktop_lib::config::load().fetch_interval_secs, None);
}

#[test]
fn the_cli_and_the_gui_plan_the_same_thing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = diverse_repos(tmp.path());

    let window = app();
    call(&window, "start_scan", json!({ "roots": [&root], "nested": false })).unwrap();
    eventually("the fixture to be probed", || {
        let snaps = call(&window, "get_snapshot", json!({})).unwrap();
        (snaps.as_array().unwrap().len() == 4).then_some(())
    });
    let action = Action::Pull { mode: PullMode::FfOnly };
    let sheet = call(&window, "plan", json!({ "action": action, "selection": Selection::All }))
        .expect("plan");
    let view: git_scylla_engine::PlanView =
        serde_json::from_value(sheet["view"].clone()).expect("a PlanView crossed the boundary");

    let out = Command::new(cli_binary())
        .args(["pull", "--dry-run", "--mode", "ff-only", &root.to_string_lossy()])
        .output()
        .expect("run git-scylla");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let from_cli = String::from_utf8(out.stdout).unwrap();

    assert_eq!(
        view.render(),
        from_cli,
        "the two surfaces disagree about what pulling this fixture would do"
    );
    assert!(view.eligible.is_some(), "{from_cli}");
    assert!(view.skips.len() >= 2, "{from_cli}");
}

fn diverse_repos(dir: &Path) -> PathBuf {
    let upstream = dir.join("upstream.git");
    git(dir, &["init", "--bare", "-b", "main", upstream.to_str().unwrap()]);

    let seed = dir.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-b", "main", "."]);
    std::fs::write(seed.join("a.txt"), "a\n").unwrap();
    git(&seed, &["add", "a.txt"]);
    git(&seed, &["commit", "-m", "c1"]);
    git(&seed, &["remote", "add", "origin", upstream.to_str().unwrap()]);
    git(&seed, &["push", "-u", "origin", "main"]);

    let root = dir.join("repos");
    std::fs::create_dir_all(&root).unwrap();
    for name in ["behind0", "behind1", "dirty"] {
        git(&root, &["clone", upstream.to_str().unwrap(), name]);
    }

    std::fs::write(seed.join("b.txt"), "b\n").unwrap();
    git(&seed, &["add", "b.txt"]);
    git(&seed, &["commit", "-m", "c2"]);
    git(&seed, &["push", "origin", "main"]);
    for name in ["behind0", "behind1", "dirty"] {
        git(&root.join(name), &["fetch", "origin"]);
    }
    std::fs::write(root.join("dirty/a.txt"), "changed\n").unwrap();

    let lonely = root.join("lonely");
    std::fs::create_dir_all(&lonely).unwrap();
    git(&lonely, &["init", "-b", "main", "."]);
    std::fs::write(lonely.join("a.txt"), "a\n").unwrap();
    git(&lonely, &["add", "a.txt"]);
    git(&lonely, &["commit", "-m", "c1"]);

    root.canonicalize().unwrap()
}

fn cli_binary() -> PathBuf {
    let mut dir = std::env::current_exe().expect("current_exe");
    dir.pop(); // deps/
    dir.pop(); // <profile>/
    let bin = dir.join("git-scylla");
    assert!(
        bin.exists(),
        "{} is missing. This test compares the two surfaces, so it needs the CLI: \
         run `cargo test --all`, or `cargo build -p git-scylla-cli` first.",
        bin.display()
    );
    bin
}

#[test]
fn the_drawers_banner_is_the_sentence_the_cli_prints() {
    let summary = BatchSummary {
        ok: 31,
        failed: 3,
        skipped: 13,
        cancelled: 0,
        pending: 0,
        duration: std::time::Duration::from_millis(4230),
    };
    let ui = UiEvent::from(git_scylla_engine::Event::BatchDone { id: BatchId(1), summary });
    let json = serde_json::to_value(&ui).unwrap();

    assert_eq!(json["type"], "BatchDone", "projected, not passed through as Engine");
    assert_eq!(json["value"]["line"], summary.render());
    assert_eq!(json["value"]["line"], "31 ok, 3 failed, 13 skipped in 4.2s");
    assert_eq!(json["value"]["summary"]["failed"], 3);
}

#[test]
fn a_job_event_says_which_batch_and_who_asked() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 2);
    let window = app();
    let mut events = window.state::<App>().engine.subscribe();
    call(&window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();
    eventually("2 repositories to be probed", || {
        let snaps = call(&window, "get_snapshot", json!({})).unwrap();
        (snaps.as_array().unwrap().len() == 2).then_some(())
    });

    let action =
        Action::Commit { message: "from the drawer".into(), stage_all: true, no_verify: false };
    std::fs::write(tmp.path().join("repos/r0/new.txt"), "x\n").unwrap();
    let r0 = call(&window, "get_snapshot", json!({}))
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["path"].as_str().unwrap().ends_with("r0"))
        .unwrap()
        .clone();
    call(&window, "refresh_repo", json!({ "id": r0["id"] })).expect("refresh_repo");
    let sheet = eventually("one repository to become committable", || {
        let sheet = call(&window, "plan", json!({ "action": action, "selection": Selection::All }))
            .unwrap();
        (sheet["plan"]["eligible"].as_array().unwrap().len() == 1).then_some(sheet)
    });
    let batch =
        call(&window, "start_batch", json!({ "plan": sheet["plan"] })).expect("start_batch");

    let mut seen = 0;
    let mut states: Vec<String> = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        let Ok(event) = events.try_recv() else {
            std::thread::sleep(std::time::Duration::from_millis(20));
            continue;
        };
        let done = matches!(event, git_scylla_engine::Event::BatchDone { .. });
        let json = serde_json::to_value(UiEvent::from(event)).unwrap();
        if json["value"]["type"] == "JobStateChanged" {
            let v = &json["value"]["value"];
            assert_eq!(v["batch"], batch, "a batch job must say which batch");
            assert_eq!(v["origin"], "User");
            states.push(v["state"]["type"].as_str().unwrap().to_string());
            seen += 1;
        }
        if done {
            break;
        }
    }
    assert!(seen >= 4, "only {seen} job events crossed: {states:?}");
    assert!(states.contains(&"Queued".to_string()), "{states:?}");
    assert!(states.contains(&"Skipped".to_string()), "{states:?}");
    assert!(states.contains(&"Ok".to_string()), "{states:?}");
}

/// The row for the repository at `root/name`, as the grid would get it.
fn row(window: &WebviewWindow<tauri::test::MockRuntime>, root: &Path, name: &str) -> Option<Value> {
    let path = root.join(name);
    call(window, "get_snapshot", json!({}))
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|s| Path::new(s["path"].as_str().unwrap()) == path)
        .cloned()
}

/// Whether the engine trusts the repository at `root/name` to be watched.
/// Not on the wire, so asked of the engine directly.
fn watched(
    window: &WebviewWindow<tauri::test::MockRuntime>,
    root: &Path,
    name: &str,
) -> Option<()> {
    let engine = window.state::<App>().engine.clone();
    let snaps = tauri::async_runtime::block_on(engine.snapshot()).unwrap();
    snaps.iter().any(|s| s.path == root.join(name) && s.watched).then_some(())
}

#[test]
fn a_repository_found_by_the_scan_is_re_probed_when_edited() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 1);
    let window = app();
    call(&window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();
    eventually("the scanned repository to be watched", || watched(&window, &root, "r0"));

    std::fs::write(root.join("r0/new.txt"), "x\n").unwrap();
    eventually("an edit in it to re-probe it", || {
        let r0 = row(&window, &root, "r0")?;
        (r0["work"]["untracked"] == 1).then_some(())
    });
}

#[test]
fn a_repository_created_after_the_scan_is_watched_like_the_rest() {
    // The watcher's index used to be rebuilt only when a scan settled, so a
    // repository discovered later was probed once and then never again: an
    // edit in it belonged to no repository.
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 1);
    let window = app();
    let mut events = window.state::<App>().engine.subscribe();
    call(&window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();
    eventually("the scan to settle", || match events.try_recv() {
        Ok(git_scylla_engine::Event::ScanDone { .. }) => Some(()),
        _ => None,
    });

    // No remote, deliberately: a background fetch re-probes a repository on
    // its own schedule, and would hide whether the watcher did.
    git(&root, &["init", "-b", "main", "fresh"]);
    eventually("the new repository to be discovered", || row(&window, &root, "fresh"));
    eventually("the new repository to be watched", || watched(&window, &root, "fresh"));

    std::fs::write(root.join("fresh/new.txt"), "x\n").unwrap();
    eventually("an edit in it to re-probe it", || {
        let fresh = row(&window, &root, "fresh")?;
        (fresh["work"]["untracked"] == 1).then_some(())
    });
}

#[test]
fn a_repository_left_under_a_root_no_longer_watched_is_not_watched() {
    // The index used to take every repository the engine held, so one found
    // under an earlier root stayed watched after the roots changed: no change
    // in it could reach the watcher, yet its snapshot never went stale.
    let tmp = tempfile::tempdir().unwrap();
    let old = repos(&tmp.path().join("old"), 1);
    let new = repos(&tmp.path().join("new"), 1);
    let engine = Config {
        policy: git_scylla_engine::Policy {
            max_snapshot_age: std::time::Duration::from_millis(1),
            ..Default::default()
        },
        ..Config::default()
    };
    let window = mock_app(engine, Default::default()).1;
    call(&window, "start_scan", json!({ "roots": [old], "nested": false })).unwrap();
    eventually("the first root's repository to be watched", || watched(&window, &old, "r0"));

    call(&window, "start_scan", json!({ "roots": [new], "nested": false })).unwrap();
    eventually("the second root's repository to be watched", || watched(&window, &new, "r0"));
    assert!(
        watched(&window, &old, "r0").is_none(),
        "a repository under a root nobody watches is trusted as watched"
    );

    std::thread::sleep(std::time::Duration::from_millis(20));
    let engine = window.state::<App>().engine.clone();
    let plan = tauri::async_runtime::block_on(
        engine.plan(Action::Pull { mode: PullMode::FfOnly }, Selection::All),
    )
    .unwrap();
    let reason = |root: &Path| {
        let id = row(&window, root, "r0").unwrap()["id"].clone();
        let id: git_scylla_core::RepoId = serde_json::from_value(id).unwrap();
        plan.skipped.iter().find(|(s, _)| *s == id).map(|(_, why)| why.clone())
    };
    assert_eq!(reason(&old), Some(git_scylla_core::SkipReason::SnapshotStale));
    assert_eq!(reason(&new), Some(git_scylla_core::SkipReason::NoUpstream));
}

/// The engine the app starts, as `run()` configures it.
fn app_engine() -> Config {
    Config { cache: git_scylla_engine::CacheMode::ReadWrite, ..Config::default() }
}

/// A `git` alias that ignores `SIGTERM`, sleeping a second at a time for a
/// minute, and writes its pid to `stubborn.pid` in `dir` as it starts.
///
/// A second at a time because a group `SIGTERM` kills the `sleep` and the
/// trapping shell falls through to the next one: only `SIGKILL` stops it.
/// A minute so that it cannot end on its own while a test is looking for it,
/// however slowly the machine runs.
fn stubborn(dir: &Path) -> Action {
    let script = dir.join("stubborn.sh");
    let pid = dir.join("stubborn.pid");
    std::fs::write(
        &script,
        "#!/bin/sh\ntrap '' TERM\necho $$ > \"$1.tmp\"\nmv \"$1.tmp\" \"$1\"\n\
         i=0\nwhile [ $i -lt 60 ]; do sleep 1; i=$((i + 1)); done\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    Action::Custom {
        args: vec![
            "-c".into(),
            format!("alias.stall=!{} {}", script.display(), pid.display()),
            "stall".into(),
        ],
        // A network job, for the longer deadline: the job's own timeout must
        // not be what stops it.
        network: true,
        mutating: false,
    }
}

/// Scan `root`, which holds one repository, start `action` in it, and wait
/// until it is running.
fn run_in_flight(window: &WebviewWindow<MockRuntime>, root: &Path, action: Action) {
    let mut events = window.state::<App>().engine.subscribe();
    call(window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();
    let id = eventually("the repository to be probed", || {
        let snaps = call(window, "get_snapshot", json!({})).unwrap();
        snaps.as_array().unwrap().first().map(|s| s["id"].clone())
    });
    let plan = json!({
        "action": action,
        "eligible": [[id, action]],
        "skipped": [],
        "considered": 1,
        "warning": null,
    });
    call(window, "start_batch", json!({ "plan": plan })).expect("start_batch");
    eventually("the job to be running", || match events.try_recv() {
        Ok(git_scylla_engine::Event::JobStateChanged {
            state: git_scylla_core::JobState::Running,
            ..
        }) => Some(()),
        _ => None,
    });
}

/// The pid the stubborn script in `dir` wrote as it started, once it has.
fn stubborn_pid(dir: &Path) -> u32 {
    eventually("the stubborn script to start", || {
        std::fs::read_to_string(dir.join("stubborn.pid")).ok()?.trim().parse().ok()
    })
}

fn is_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[test]
fn quitting_the_app_leaves_no_git_running() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 1);
    let (app, window) = mock_app(app_engine(), Default::default());
    run_in_flight(&window, &root, stubborn(tmp.path()));
    // A job is running before its `git` is: wait for the script itself, or
    // quitting could beat it to the start and there would be nothing to kill.
    let pid = stubborn_pid(tmp.path());

    let took = quit(app);

    // A killed shell is a zombie until launchd reaps it, which is quick but
    // not instant once its parent `git` has gone too.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while is_alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let survived = is_alive(pid);
    if survived {
        let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
    assert!(!survived, "a git started by the app outlived quitting it");
    assert!(took < git_scylla_desktop_lib::QUIT_LIMIT, "quitting took {took:?}");
}

#[test]
fn quitting_writes_the_startup_cache_as_it_stands() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 1);
    let (app, window) = mock_app(app_engine(), Default::default());
    call(&window, "start_scan", json!({ "roots": [root], "nested": false })).unwrap();
    let r0 = eventually("the repository to be probed", || row(&window, &root, "r0"));

    // Well inside the cache's debounce window by the time the app quits.
    std::fs::write(root.join("r0/new.txt"), "x\n").unwrap();
    call(&window, "refresh_repo", json!({ "id": r0["id"] })).unwrap();
    eventually("the edit to be probed", || {
        (row(&window, &root, "r0")?["work"]["untracked"] == 1).then_some(())
    });
    quit(app);

    let cache = git_scylla_store::Cache::load_for(std::slice::from_ref(&root))
        .expect("quitting wrote no startup cache");
    assert_eq!(cache.repos.len(), 1);
    assert_eq!(cache.repos[0].work.untracked, 1, "the cache missed the last edit");
}

#[test]
fn quitting_does_not_wait_for_ever_on_the_engine() {
    let _state = StateDir::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = repos(tmp.path(), 1);
    let window = mock_app(app_engine(), Default::default()).1;
    run_in_flight(&window, &root, stubborn(tmp.path()));
    let pid = stubborn_pid(tmp.path());

    // Shorter than the stubborn job takes to be killed, so the engine is
    // still waiting for it when the app stops waiting for the engine.
    let limit = std::time::Duration::from_millis(300);
    let started = std::time::Instant::now();
    tauri::async_runtime::block_on(window.state::<App>().shut_down(limit));
    let took = started.elapsed();
    // The engine kills it in its own time, which this test does not wait for.
    let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
    assert!(took < limit * 3, "shutting down took {took:?} against a limit of {limit:?}");
}
