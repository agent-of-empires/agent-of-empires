//! `aoe agents detect`: the hidden fixture command that runs a detection
//! manifest over a saved pane. Exit 0 a rule matched, 1 none did, 2 bad input.

use std::path::Path;
use std::process::Command;

const MANIFEST: &str = r#"
id = "fixture"
[[rules]]
id = "working"
state = "running"
priority = 500
region = "whole_recent"
visible = true
contains = ["working"]
"#;

fn run(home: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_aoe"))
        .args(["agents", "detect"])
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("AOE_TMUX_SOCKET", home.join("tmux.sock"))
        .env_remove("AGENT_OF_EMPIRES_PROFILE")
        .output()
        .expect("run aoe");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn agents_detect_reads_a_plugin_manifest_as_a_takeover_does() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path();
    let write = |name: &str, content: &str| {
        let path = home.join(name);
        std::fs::write(&path, content).expect("write fixture");
        path.to_string_lossy().into_owned()
    };
    let manifest = write(
        "aoe-plugin.toml",
        r#"
id = "test.detect"
name = "Detect"
version = "1.0.0"
api_version = 76
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "claude"
command = "claude"
provider_versions = [">=1.0.0"]
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
id = "working"
status = "running"
contains = "working"
[[agent_integrations.detection.pane]]
id = "done"
status = "idle"
contains = "done"
not = [{ region = "osc_title", contains = "busy" }]
"#,
    );
    let done = write("done.txt", "done\n");
    let busy = write("busy.txt", "working\n");
    let quiet = write("quiet.txt", "nothing to see\n");
    let hook = write("hook", "running\n");
    for (pane, hook, title, code, rule, status) in [
        (&busy, Some(&hook), None, 0, Some("working"), "running"),
        (&quiet, Some(&hook), None, 0, Some("owned_hook"), "running"),
        (&quiet, None, None, 1, None, "idle"),
        // An omitted title was never read, unlike an empty one.
        (&done, Some(&hook), None, 0, Some("owned_hook"), "running"),
        (&done, Some(&hook), Some(""), 0, Some("done"), "idle"),
    ] {
        let mut args = vec!["--manifest", &manifest, "--pane", pane, "--json"];
        if let Some(hook) = hook {
            args.extend(["--hook", hook]);
        }
        if let Some(title) = title {
            args.extend(["--osc-title", title]);
        }
        let (got, stdout, stderr) = run(home, &args);
        assert_eq!(got, Some(code), "{stdout}{stderr}");
        let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
        assert_eq!(json["rule"].as_str(), rule, "{stdout}");
        assert_eq!(json["status"], status, "{stdout}");
    }
}

#[test]
fn agents_detect_reports_the_deciding_rule_and_exit_code() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path();
    let write = |name: &str, content: &str| {
        let path = home.join(name);
        std::fs::write(&path, content).expect("write fixture");
        path.to_string_lossy().into_owned()
    };
    let manifest = write("manifest.toml", MANIFEST);
    let busy = write("busy.txt", "Wor\x1b[1mking\x1b[0m on it\n");
    let quiet = write("quiet.txt", "nothing to see\n");
    let broken = write("broken.toml", "not = [valid");
    let hook = write("hook", "waiting\n");

    let (code, stdout, _) = run(home, &["--manifest", &manifest, "--pane", &busy, "--json"]);
    assert_eq!(code, Some(0));
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(
        json,
        serde_json::json!({
            "matched": true,
            "rule": "working",
            "status": "running",
            "visible": true,
            "diagnostic": null,
            "mode": null,
        })
    );

    let (code, stdout, _) = run(home, &["--manifest", &manifest, "--pane", &quiet, "--json"]);
    assert_eq!(code, Some(1));
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(json["matched"], false);
    assert_eq!(json["rule"], serde_json::Value::Null);
    assert_eq!(json["status"], serde_json::Value::Null);

    // A hook status alone decides the rule `hook_waiting` shared by every manifest.
    let (code, stdout, _) = run(
        home,
        &[
            "--manifest",
            &manifest,
            "--pane",
            &write("empty.txt", ""),
            "--hook",
            &hook,
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{stdout}");
    assert!(stdout.contains("\"hook_waiting\""), "{stdout}");

    // The mode line is read below the input box whether or not a rule decides.
    let moded = write(
        "moded.toml",
        &format!(
            "{MANIFEST}[input_box]\nprompt = '>'\n[mode]\nline = '^\u{bb} (?P<label>.+ on)$'\n"
        ),
    );
    for (pane, code, rule, mode) in [
        (
            "working on it\n> \n\u{2500}\u{2500}\u{2500}\n\u{bb} auto mode on\n",
            0,
            "working",
            "auto mode on",
        ),
        (
            "nothing to see\n> \n\u{2500}\u{2500}\u{2500}\n\u{bb} plan mode on\n",
            1,
            "",
            "plan mode on",
        ),
    ] {
        let pane = write("moded.txt", pane);
        let (got, stdout, _) = run(home, &["--manifest", &moded, "--pane", &pane, "--json"]);
        assert_eq!(got, Some(code), "{stdout}");
        let json: serde_json::Value = serde_json::from_str(&stdout).expect("json");
        assert_eq!(json["rule"].as_str().unwrap_or(""), rule, "{stdout}");
        assert_eq!(json["mode"], mode, "{stdout}");
    }

    for args in [
        vec!["--manifest", &broken, "--pane", &busy],
        vec!["--manifest", &manifest, "--pane", "/nonexistent/pane"],
        vec!["--manifest", &manifest, "--pane", &busy, "--hook", &quiet],
    ] {
        let (code, stdout, stderr) = run(home, &args);
        assert_eq!(code, Some(2), "{args:?}");
        assert!(stdout.is_empty(), "{args:?}: {stdout}");
        assert!(stderr.contains("Error:"), "{args:?}: {stderr}");
    }
}
