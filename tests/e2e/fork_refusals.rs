//! `aoe add --fork-from` refusals that do not depend on the agent. No agent
//! runs, so each refusal is observed through the CLI, `sessions.json` and the
//! scratch root.

use serde_json::json;
use serial_test::parallel;

use crate::harness::{app_dir_in, TuiTestHarness};

/// Each refusal fires before provisioning, so nothing is persisted or left on
/// disk. The flag cases use a parent with no conversation: if their gate
/// regressed, the parent refusal would answer instead and the message differs.
#[test]
#[parallel]
fn fork_from_refusals_persist_nothing() {
    let mut h = TuiTestHarness::new("fork_refusals");
    h.use_codex_agent();
    let project = h.project_path();
    let path = project.to_str().unwrap();
    for title in ["Bare", "Unlaunched"] {
        h.run_cli_ok(&["add", path, "-t", title]);
    }
    h.run_cli_ok(&["serve", "--stop"]);
    let mut sessions = h.read_sessions();
    let unlaunched = sessions
        .as_array_mut()
        .and_then(|rows| rows.iter_mut().find(|s| s["title"] == "Unlaunched"))
        .expect("Unlaunched parent present");
    unlaunched["agent_session_id"] = json!("99999999-8888-7777-6666-555555555555");
    unlaunched["resume_intent"] = json!({ "kind": "Fork", "value": { "from": "parent-id" } });
    std::fs::write(h.sessions_path(), serde_json::to_string(&sessions).unwrap()).unwrap();

    let flags = |extra: &'static [&'static str]| ("Bare", extra, "cannot use scratch");
    let cases = [
        flags(&["--worktree", "wt-branch"]),
        flags(&["--scratch"]),
        flags(&["--sandbox"]),
        flags(&["--no-sandbox"]),
        // A terminal fork cannot carry its state onto a structured session;
        // `--scratch` makes a late rejection observable as a leaked dir.
        (
            "Bare",
            &["--scratch", "--structured-view"][..],
            "combined with --structured-view",
        ),
        ("Bare", &[][..], "Nothing to fork"),
        ("Unlaunched", &[][..], "Nothing to fork"),
    ];
    let scratch_root = app_dir_in(h.home_path()).join("scratch");
    for (parent, extra, message) in cases {
        let rows_before = h.read_sessions();
        let mut args = vec!["add"];
        if !extra.contains(&"--scratch") {
            args.push(path);
        }
        args.extend_from_slice(extra);
        args.extend_from_slice(&["-t", "Child", "--fork-from", parent]);
        let stderr = h.run_cli_err(&args);
        assert!(stderr.contains(message), "{extra:?}: {stderr}");
        assert_eq!(h.read_sessions(), rows_before, "{extra:?} persisted a row");
        assert!(
            !scratch_root.exists() || std::fs::read_dir(&scratch_root).unwrap().next().is_none(),
            "{extra:?} leaked a scratch dir"
        );
    }
}
