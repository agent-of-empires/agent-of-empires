//! Native Pi fork dispatch, child identity persistence, and fail-closed launches.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;
use serial_test::parallel;

use crate::harness::{
    require_tmux, session_by_title, wait_until, write_executable, TuiTestHarness,
};

const PARENT_ID: &str = "11111111-2222-4333-8444-555555555555";

fn pi_parent(h: &mut TuiTestHarness, help: &str) -> PathBuf {
    let store = h.home_path().join("pi sessions");
    std::fs::create_dir_all(&store).unwrap();
    h.set_env("PI_CODING_AGENT_SESSION_DIR", store.to_str().unwrap());
    h.set_env(
        "PI_CODING_AGENT_DIR",
        h.home_path().join(".pi/agent").to_str().unwrap(),
    );
    let bin = h.install_path_command("pi");
    write_executable(
        &bin.join("pi"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = --help ]; then\n  printf '%s\\n' {}\n  exit 0\nfi\n{}",
            shell_words::quote(help),
            r#"set -eu
mkdir -p "$HOME/pi-launches"
record="$HOME/pi-launches/$$"
printf '%s\n' "$@" > "$record.tmp"
parent= child= session=
store="$PI_CODING_AGENT_SESSION_DIR"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --fork) parent="$2"; shift ;;
    --session-id) child="$2"; shift ;;
    --session) session="$2"; shift ;;
    --session-dir) store="$2"; shift ;;
  esac
  shift
done
if [ -n "$parent" ]; then
  file="$store/fork_$child.jsonl"
  printf '{"type":"session","version":3,"id":"%s","cwd":"%s"}\n' "$child" "$PWD" > "$file"
  tail -n +2 "$parent" >> "$file"
else
  file="$session"
  [ -f "$file" ] || exit 1
  child=$(sed -n '1s/.*"id":"\([^"]*\)".*/\1/p' "$file")
fi
if [ -n "${AOE_SESSION_ID_FILE:-}" ]; then
  suffix="${AOE_SESSION_SOURCE:+.$AOE_SESSION_SOURCE}"
  printf '%s' "$child" > "$AOE_SESSION_ID_FILE$suffix"
  printf '%s' "$file" > "$(dirname "$AOE_SESSION_ID_FILE")/session_path$suffix"
fi
mv "$record.tmp" "$record.argv"
exec sleep 600
"#
        ),
    );
    let project = h.project_path();
    let transcript = store.join(format!("parent_{PARENT_ID}.jsonl"));
    let header = json!({
        "type": "session", "version": 3, "id": PARENT_ID,
        "cwd": project.to_str().unwrap(),
    });
    std::fs::write(
        &transcript,
        format!("{header}\n{}\n", json!({"type": "message", "id": "saved-message", "message": {"role": "user", "content": [{"type": "text", "text": "saved parent context"}]}})),
    ).unwrap();
    h.run_cli_ok(&[
        "add",
        project.to_str().unwrap(),
        "--tool",
        "pi",
        "-t",
        "PiParent",
    ]);
    h.run_cli_ok(&[
        "session",
        "set-session-id",
        "PiParent",
        PARENT_ID,
        "--store",
        transcript.to_str().unwrap(),
    ]);
    transcript
}

fn launches(h: &TuiTestHarness, count: usize) -> Vec<Vec<String>> {
    wait_until(Duration::from_secs(20), Duration::from_millis(50), || {
        let launches: Vec<Vec<String>> = std::fs::read_dir(h.home_path().join("pi-launches"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "argv"))
            .map(|entry| {
                std::fs::read_to_string(entry.path())
                    .unwrap()
                    .lines()
                    .map(str::to_owned)
                    .collect()
            })
            .collect();
        if launches.len() == count {
            Ok(launches)
        } else {
            Err(format!(
                "expected {count} complete Pi launches, got {launches:?}"
            ))
        }
    })
}

#[test]
#[parallel]
fn pi_fork_refuses_unpinnable_launches_without_changing_the_seed() {
    require_tmux!();
    for (case, help, command, routed_path) in [
        (
            "no_fork",
            "--session-id <id>\n--session <path|id>",
            None,
            false,
        ),
        (
            "no_pin",
            "--fork <path|id>\n--session <path|id>",
            None,
            false,
        ),
        (
            "wrong_flag",
            "--forked <id>\n--session-id <id>\n--session <path|id>",
            None,
            false,
        ),
        (
            "wrapper",
            "--fork <path|id>\n--session-id <id>",
            Some("sh -c pi"),
            false,
        ),
        (
            "routed_path",
            "--fork <path|id>\n--session-id <id>",
            None,
            true,
        ),
    ] {
        let mut h = TuiTestHarness::new_in_tmp(&format!("pi_fork_{case}"));
        let transcript = pi_parent(&mut h, help);
        let bytes = std::fs::read(&transcript).unwrap();
        if routed_path {
            let path = format!("PATH={}/path-bin:/usr/bin:/bin", h.home_path().display());
            let config = crate::harness::app_dir_in(h.home_path()).join("config.toml");
            let seeded = std::fs::read_to_string(&config).unwrap();
            std::fs::write(
                config,
                format!(
                    "environment = [{}]\n{seeded}",
                    serde_json::to_string(&path).unwrap()
                ),
            )
            .unwrap();
        }
        let project = h.project_path();
        let mut args = vec![
            "add",
            project.to_str().unwrap(),
            "-t",
            "PiChild",
            "--fork-from",
            "PiParent",
        ];
        if let Some(command) = command {
            args.extend(["--cmd", command]);
        }
        h.run_cli_ok(&args);
        let before = h.read_sessions();
        let output = h.run_cli(&["session", "start", "PiChild"]);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{case}: launch must be refused, stderr: {error}"
        );
        if command.is_none() {
            assert!(error.contains("Pi fork needs"), "{case}: {error}");
        }
        assert!(
            !h.home_path().join("pi-launches").exists(),
            "{case}: Pi must not dispatch"
        );
        let after = h.read_sessions();
        for field in [
            "agent_session_id",
            "agent_session_binding",
            "resume_intent",
            "resume_binding",
            "active_execution",
            "pi_session_path",
        ] {
            assert_eq!(
                session_by_title(&before, "PiChild")[field],
                session_by_title(&after, "PiChild")[field],
                "{case}: refusal changed {field}"
            );
        }
        assert_eq!(
            session_by_title(&before, "PiParent"),
            session_by_title(&after, "PiParent")
        );
        assert_eq!(std::fs::read(&transcript).unwrap(), bytes);
    }
}
