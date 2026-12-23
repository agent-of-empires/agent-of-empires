use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use serial_test::parallel;

use crate::harness::{require_tmux, TuiTestHarness};

const TITLE: &str = "ResumeFallbackE2E";
const FAKE_AGENT: &str = "claude";
const STALE_SID: &str = "11111111-1111-4111-8111-111111111111";

fn session_by_title<'a>(sessions: &'a Value, title: &str) -> &'a Value {
    sessions
        .as_array()
        .and_then(|arr| arr.iter().find(|s| s["title"].as_str() == Some(title)))
        .unwrap_or_else(|| panic!("no session titled '{title}' in sessions.json"))
}

fn patch_session<F>(h: &TuiTestHarness, title: &str, patch: F)
where
    F: FnOnce(&mut Map<String, Value>),
{
    let path = h.sessions_path();
    let mut sessions = h.read_sessions();
    let row = sessions
        .as_array_mut()
        .and_then(|arr| arr.iter_mut().find(|s| s["title"].as_str() == Some(title)))
        .unwrap_or_else(|| panic!("no session titled '{title}' in sessions.json"));
    let row = row.as_object_mut().expect("session row must be an object");
    patch(row);
    fs::write(&path, serde_json::to_string_pretty(&sessions).unwrap())
        .unwrap_or_else(|e| panic!("failed to write {}: {}", path.display(), e));
}

fn assert_default_resume_intent(row: &Value) {
    let intent = &row["resume_intent"];
    assert!(
        intent.is_null() || intent["kind"].as_str() == Some("Default"),
        "resume_intent should be absent/null/default, got {intent:?}"
    );
}

fn install_fake_agent(h: &mut TuiTestHarness, reject_stale: bool) -> PathBuf {
    let bin = h.install_path_command(FAKE_AGENT);
    let log = h.home_path().join("resume-fallback-agent.log");
    let rejection = if reject_stale {
        format!("case \"$*\" in\n  *{STALE_SID}*) exit 42 ;;\nesac\n")
    } else {
        String::new()
    };
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\n{}exec sleep 30\n",
        sh_quote(&log),
        rejection,
    );
    let script_path = bin.join(FAKE_AGENT);
    fs::write(&script_path, script).expect("write fake agent");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .expect("chmod fake agent");
    }
    log
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn read_log_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn wait_for_logged_args(path: &Path, sid: &str) -> Vec<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let lines = read_log_lines(path);
        if lines.iter().any(|line| line.contains(sid)) {
            return lines;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agent never received {sid}: {lines:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A stored transcript makes this a resume rather than an empty-thread fresh pin.
fn seed_claude_transcript(h: &TuiTestHarness, project_path: &Path, sid: &str) -> PathBuf {
    let canonical = fs::canonicalize(project_path).unwrap_or_else(|_| project_path.to_path_buf());
    let encoded: String = canonical
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let dir = h.home_path().join(".claude").join("projects").join(encoded);
    fs::create_dir_all(&dir).expect("create claude projects dir");
    let path = dir.join(format!("{sid}.jsonl"));
    fs::write(&path, "{}\n").expect("write claude transcript");
    path
}

struct StopSessionOnDrop<'a> {
    h: &'a TuiTestHarness,
}

impl Drop for StopSessionOnDrop<'_> {
    fn drop(&mut self) {
        let _ = self.h.run_cli(&["session", "stop", TITLE]);
    }
}

#[test]
#[parallel]
fn daemon_restart_settles_transient_probe_failure_without_replaying() {
    require_tmux!();
    let real_tmux = which::which("tmux").expect("resolve tmux before installing the shim");
    let mut h = TuiTestHarness::new_in_tmp("resume_transient_probe");
    let log = install_fake_agent(&mut h, false);
    let project = h.project_path();
    h.run_cli_ok(&[
        "add",
        project.to_str().unwrap(),
        "--cmd",
        FAKE_AGENT,
        "-t",
        TITLE,
    ]);
    let transcript = seed_claude_transcript(&h, &project, STALE_SID);
    patch_session(&h, TITLE, |row| {
        row.insert("agent_session_id".into(), Value::String(STALE_SID.into()));
        row.insert(
            "agent_session_binding".into(),
            serde_json::json!({
                "session_id": STALE_SID,
                "execution": null,
                "provenance": "unknown",
                "transcript_path": null
            }),
        );
        row.remove("active_execution");
    });
    let bin = h.install_path_command("tmux");
    let shim = bin.join("tmux");
    let launch = h.home_path().join("restart-dispatched");
    let failures = h.home_path().join("restart-probe-failures");
    fs::write(
        shim,
        format!(
            "#!/bin/sh\ncase \" $* \" in\n\
             *' new-session '*) echo launch >> {launch};;\n\
             *' display-message '*'#{{window_linked}}'*)\n\
             if [ -e {launch} ] && [ \"$(wc -l < {failures})\" -lt 4 ]; then\n\
               echo failure >> {failures}; exit 1\n\
             fi;;\nesac\nexec {tmux} \"$@\"\n",
            launch = sh_quote(&launch),
            failures = sh_quote(&failures),
            tmux = sh_quote(&real_tmux),
        ),
    )
    .unwrap();
    fs::write(&failures, "").unwrap();
    let _cleanup = StopSessionOnDrop { h: &h };

    let restarted = h.run_cli(&["session", "restart", TITLE]);
    assert!(
        !restarted.status.success(),
        "uncertain launch must still be refused"
    );
    assert!(restarted.stdout.is_empty(), "{restarted:?}");
    let stderr = String::from_utf8_lossy(&restarted.stderr);
    assert!(stderr.contains("Restart outcome unconfirmed"), "{stderr}");
    let sessions = crate::harness::wait_until(
        std::time::Duration::from_secs(10),
        std::time::Duration::from_millis(50),
        || {
            let sessions = h.read_sessions();
            let row = session_by_title(&sessions, TITLE);
            let settled = row["lifecycle_reservation"].is_null()
                && row["unproven_native_birth_generation"].is_null()
                && fs::read_to_string(&failures).is_ok_and(|log| log.lines().count() == 4);
            if settled {
                Ok(sessions)
            } else {
                Err(format!("restart settlement is pending: {row}"))
            }
        },
    );
    assert_eq!(
        fs::read_to_string(&failures).unwrap(),
        "failure\nfailure\nfailure\nfailure\n"
    );
    assert_eq!(fs::read_to_string(&launch).unwrap(), "launch\n");
    let row = session_by_title(&sessions, TITLE);
    assert_eq!(row["agent_session_id"].as_str(), Some(STALE_SID));
    assert_eq!(fs::read_to_string(transcript).unwrap(), "{}\n");
    assert!(wait_for_logged_args(&log, STALE_SID)
        .iter()
        .any(|line| line.contains("--resume")));
}

#[test]
#[parallel]
fn migrated_unknown_restart_resumes_the_stored_conversation() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("resume_unknown_restart");
    let log = install_fake_agent(&mut h, false);
    let project = h.project_path();
    let add = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "--cmd",
        FAKE_AGENT,
        "-t",
        TITLE,
    ]);
    assert!(add.status.success(), "{add:?}");
    let _cleanup = StopSessionOnDrop { h: &h };
    let transcript = seed_claude_transcript(&h, &project, STALE_SID);
    let original = fs::read(&transcript).unwrap();
    patch_session(&h, TITLE, |row| {
        row.insert("agent_session_id".into(), Value::String(STALE_SID.into()));
        row.insert(
            "agent_session_binding".into(),
            serde_json::json!({
                "session_id": STALE_SID,
                "execution": null,
                "provenance": "unknown",
                "transcript_path": null
            }),
        );
        row.remove("resume_intent");
        row.remove("resume_binding");
        row.remove("active_execution");
    });
    let restarted = h.run_cli(&["session", "restart", TITLE]);
    assert!(restarted.status.success(), "{restarted:?}");
    assert!(!String::from_utf8_lossy(&restarted.stderr).contains("Restart finalization is pending"));
    let lines = wait_for_logged_args(&log, STALE_SID);
    assert!(
        lines
            .iter()
            .any(|line| line.contains("--resume") && line.contains(STALE_SID)),
        "restart must pass native resume flags: {lines:?}"
    );
    let sessions = h.read_sessions();
    let row = session_by_title(&sessions, TITLE);
    assert_eq!(row["agent_session_id"].as_str(), Some(STALE_SID));
    assert_default_resume_intent(row);
    assert_eq!(fs::read(&transcript).unwrap(), original);
}
