//! Terminal fork and restart behavior that does not depend on the agent, run
//! on Codex. Parents are seeded as unattributed conversations (what a
//! migration leaves), so no agent store has to be attested.

use std::time::Duration;

use serde_json::json;
use serial_test::parallel;

use crate::harness::{
    require_tmux, session_by_title, wait_until, write_executable, TuiTestHarness,
};

const PARENT_ID: &str = "11111111-2222-3333-4444-555555555555";

/// Add a Codex session titled `title` that records `PARENT_ID` without an execution.
fn unattributed_parent(h: &TuiTestHarness, title: &str) {
    let project = h.project_path();
    h.run_cli_ok(&["add", project.to_str().unwrap(), "-t", title]);
    h.run_cli_ok(&["serve", "--stop"]);
    let mut sessions = h.read_sessions();
    let parent = sessions
        .as_array_mut()
        .and_then(|rows| rows.iter_mut().find(|s| s["title"] == title))
        .expect("parent present");
    parent["agent_session_id"] = json!(PARENT_ID);
    parent["agent_session_binding"] =
        json!({ "session_id": PARENT_ID, "execution": null, "provenance": "unknown" });
    std::fs::write(h.sessions_path(), serde_json::to_string(&sessions).unwrap()).unwrap();
}

/// A fork pre-pins a fresh child id plus a one-shot `Fork` intent pointing at
/// the parent's id, and leaves the parent untouched.
#[test]
#[parallel]
fn fork_from_seeds_child_with_fork_intent() {
    let mut h = TuiTestHarness::new("fork_neutral_seed");
    h.use_codex_agent();
    unattributed_parent(&h, "Parent");
    let parent_before = session_by_title(&h.read_sessions(), "Parent").clone();

    let project = h.project_path();
    h.run_cli_ok(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "Child",
        "--fork-from",
        "Parent",
    ]);
    let sessions = h.read_sessions();
    let child = session_by_title(&sessions, "Child");
    let child_id = child["agent_session_id"].as_str().expect("child id pinned");
    assert_ne!(child_id, PARENT_ID, "child must fork into a new id");
    assert_eq!(child["resume_intent"]["kind"].as_str(), Some("Fork"));
    assert_eq!(
        child["resume_intent"]["value"]["from"].as_str(),
        Some(PARENT_ID)
    );
    assert_eq!(session_by_title(&sessions, "Parent"), &parent_before);
}

/// A captured id is agent-specific: a child that would launch another agent is
/// refused before it is persisted.
#[test]
#[parallel]
fn fork_into_a_different_agent_is_refused() {
    let mut h = TuiTestHarness::new("fork_neutral_mismatch");
    h.use_codex_agent();
    h.install_path_command("gemini");
    unattributed_parent(&h, "Parent");

    let project = h.project_path();
    h.run_cli_err(&[
        "add",
        project.to_str().unwrap(),
        "--tool",
        "gemini",
        "-t",
        "Child",
        "--fork-from",
        "Parent",
    ]);
    assert!(h
        .read_sessions()
        .as_array()
        .is_some_and(|rows| rows.iter().all(|s| s["title"] != "Child")));
}

/// Install a `codex` shim that records `CODEX_HOME` and its arguments on a
/// launch, ignoring capability probes, then stays alive. The record is
/// published atomically once complete.
fn recording_codex(h: &TuiTestHarness, record: &std::path::Path) {
    let record = shell_words::quote(&record.to_string_lossy()).into_owned();
    write_executable(
        &h.home_path().join("path-bin/codex"),
        &format!(
            "#!/bin/sh\nfor a; do case \"$a\" in --help|--version) exit 0;; esac; done\n\
             printf '%s\\n' \"$CODEX_HOME\" \"$@\" > {record}.tmp && mv {record}.tmp {record}\n\
             exec sleep 60\n",
        ),
    );
}

/// The published launch record once it is non-empty and `done` accepts its lines.
fn launch_record(record: &std::path::Path, done: impl Fn(&[&str]) -> bool) -> String {
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let recorded = std::fs::read_to_string(record).map_err(|e| e.to_string())?;
        let lines: Vec<_> = recorded.lines().collect();
        if !lines.is_empty() && done(&lines) {
            Ok(recorded)
        } else {
            Err(recorded)
        }
    })
}

/// A fork of an unattributed parent is admitted, and its child runs the native
/// fork command against the store the configuration resolves. Linux only: on
/// macOS managed Codex preferences leave the host unattested and Child is refused.
#[cfg(target_os = "linux")]
#[test]
#[parallel]
fn fork_from_an_unattributed_parent_dispatches_against_the_configured_store() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("fork_neutral_store");
    h.use_codex_agent();
    let record = h.home_path().join("codex.record");
    recording_codex(&h, &record);
    let store = h.home_path().join("codex-store");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-test"}"#).unwrap();
    h.set_env("CODEX_HOME", store.as_os_str());
    unattributed_parent(&h, "Parent");

    let project = h.project_path();
    h.run_cli_ok(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "Child",
        "--fork-from",
        "Parent",
    ]);
    h.run_cli_ok(&["session", "start", "Child"]);
    let recorded = launch_record(&record, |lines| {
        lines.windows(2).any(|pair| pair == ["fork", PARENT_ID])
    });
    let _ = h.run_cli(&["session", "stop", "Child"]);
    assert_eq!(
        recorded.lines().next().unwrap(),
        std::fs::canonicalize(&store).unwrap().to_str().unwrap()
    );
}

/// Restarting a session that never launched dispatches a fresh launch, not a resume.
#[test]
#[parallel]
fn restarting_a_never_launched_session_dispatches_fresh() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("restart_unlaunched_codex");
    h.use_codex_agent();
    let record = h.home_path().join("codex.record");
    recording_codex(&h, &record);
    let project = h.project_path();
    h.run_cli_ok(&["add", project.to_str().unwrap(), "-t", "FreshRestart"]);
    h.run_cli_ok(&["session", "restart", "FreshRestart"]);
    let recorded = launch_record(&record, |_| true);
    let _ = h.run_cli(&["session", "stop", "FreshRestart"]);
    assert!(!recorded.lines().any(|l| l == "resume"), "{recorded}");
}
