//! `POST /api/sessions/{id}/restart` on a live structured session replaces its
//! worker: the old runner stops, a new one starts, and it accepts a prompt.

use std::time::{Duration, Instant};

use serial_test::parallel;

use crate::harness::{app_dir_in, require_node, require_tmux, wait_until, TuiTestHarness};

/// The runner pids `aoe ps --acp` lists as alive for the session.
fn alive_worker_pids(h: &TuiTestHarness, session_id: &str) -> Vec<u64> {
    let out = h.run_cli(&["ps", "--acp", "--json"]);
    let records: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or(serde_json::json!([]));
    records
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["session_id"] == session_id && r["alive"] == true)
        .filter_map(|r| r["pid"].as_u64())
        .collect()
}

#[test]
#[parallel]
fn restart_replaces_a_live_structured_worker() {
    require_tmux!();
    require_node!();
    let mut h = TuiTestHarness::new_acp(
        "RestartStructured",
        r#"{ "turns": [ { "updates": [], "stopReason": "end_turn" } ] }"#,
    );
    let captured = h.home_path().join("adapter-env");
    let script = h.home_path().join("fake-acp-script.json");
    h.install_acp_shim_capturing_env(&script, "fake-agent-acp", &captured);
    let config = app_dir_in(h.home_path()).join("config.toml");
    let runs = h.home_path().join("hook-runs");
    let hook = format!(
        "echo run >> '{0}'; echo HOOK_RUN=$(grep -c run '{0}')",
        runs.display()
    );
    let config_text = std::fs::read_to_string(&config).unwrap();
    let hook_value = serde_json::to_string(&hook).unwrap();
    std::fs::write(
        &config,
        format!("{config_text}\n[host_hooks]\nbefore_session = {hook_value}\n"),
    )
    .unwrap();
    let (port, session_id) = h.start_structured_session("RestartStructured");
    h.prompt_until_accepted(&session_id, "hello", Duration::from_secs(30));
    // Admission may only queue the prompt while the first conversation is still
    // pending. A completed native turn witnesses an attested, usable conversation.
    wait_until(Duration::from_secs(15), Duration::from_millis(100), || {
        let out = h.run_cli(&["acp", "history", &session_id, "--json"]);
        let history = String::from_utf8_lossy(&out.stdout);
        (out.status.success() && history.contains("\"Stopped\""))
            .then_some(())
            .ok_or_else(|| format!("warm-up has not finished: {history}"))
    });
    let before = wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
        alive_worker_pids(&h, &session_id)
            .first()
            .copied()
            .ok_or_else(|| "no alive worker listed".to_string())
    });

    tokio::runtime::Runtime::new()
        .expect("tokio runtime")
        .block_on(async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .expect("reqwest client");
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let resp = client
                    .post(format!(
                        "http://127.0.0.1:{port}/api/sessions/{session_id}/restart"
                    ))
                    .json(&serde_json::json!({}))
                    .send()
                    .await
                    .expect("POST restart send");
                let status = resp.status();
                if status.is_success() {
                    break;
                }
                let body = resp.text().await.unwrap_or_default();
                // The CLI-added Session reaches the server's list on its next reload,
                // which can trail the worker accepting a prompt.
                assert!(
                    status == reqwest::StatusCode::NOT_FOUND && Instant::now() < deadline,
                    "restart POST failed: {status} {body}"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });

    let after =
        wait_until(
            Duration::from_secs(20),
            Duration::from_millis(200),
            || match alive_worker_pids(&h, &session_id).as_slice() {
                [pid] if *pid != before => Ok(*pid),
                pids => Err(format!("worker not replaced yet: {pids:?} (was {before})")),
            },
        );
    assert_ne!(after, before);
    assert_eq!(std::fs::read_to_string(runs).unwrap(), "run\nrun\n");
    h.prompt_until_accepted(&session_id, "hello again", Duration::from_secs(30));
    let log_path = app_dir_in(h.home_path()).join("fake-acp.log");
    wait_until(Duration::from_secs(15), Duration::from_millis(100), || {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        log.lines()
            .any(|line| line.contains("session/prompt prompt=") && line.contains("\"hello again\""))
            .then_some(())
            .ok_or_else(|| format!("replacement did not receive the prompt: {log}"))
    });
    let mut hook_env: Vec<_> = std::fs::read_dir(captured)
        .unwrap()
        .map(|entry| {
            let env = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            env.lines()
                .find_map(|line| line.strip_prefix("HOOK_RUN="))
                .expect("hook environment reached the adapter")
                .to_owned()
        })
        .collect();
    hook_env.sort_unstable();
    assert_eq!(hook_env, ["1", "2"]);
}
