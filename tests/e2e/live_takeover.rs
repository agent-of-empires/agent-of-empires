//! E2E for the live-send takeover exit: when another surface steals the
//! size-owner lock (what the web dashboard's "take over" does), the TUI
//! must exit live mode on its own, without a keystroke, and explain who
//! took over. Guards against the old silent tug-of-war where the TUI
//! re-stole the lock on the next input batch and reverted the web's grid.

use serial_test::parallel;
use std::process::Command;
use std::time::Duration;

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

/// Replace the pre-seeded config with one that routes activation into
/// live-send (mirrors `new_session::write_config_attach_mode_live_send`).
fn write_live_send_config(h: &TuiTestHarness) {
    let config_dir = app_dir_in(h.home_path());
    let config_content = format!(
        r#"[updates]
update_check_mode = "off"

[app_state]
has_seen_welcome = true
has_responded_to_telemetry = true
last_seen_version = "{version}"
has_acknowledged_agent_hooks = true

[session]
default_tool = "fake-agent"

[tmux]
clipboard = "disabled"

{systemd_off}"#,
        version = env!("CARGO_PKG_VERSION"),
        systemd_off = crate::harness::SYSTEMD_OFF,
    );
    std::fs::write(config_dir.join("config.toml"), config_content).expect("write live-send config");
}

fn tmux_supports_vt_pipe() -> bool {
    let output = Command::new("tmux").arg("-V").output().expect("tmux -V");
    output.status.success()
        && agent_of_empires::tmux::tmux_pipe_version_supported(&String::from_utf8_lossy(
            &output.stdout,
        ))
}

fn list_sessions_on(socket: &std::path::Path) -> Vec<String> {
    let output = Command::new("tmux")
        .arg("-S")
        .arg(socket)
        .args(["list-sessions", "-F", "#{session_name}"])
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    }
}

fn pane_field(h: &TuiTestHarness, session: &str, field: &str) -> String {
    let target = format!("={session}:^");
    let out = h
        .tmux()
        .args(["display-message", "-p", "-t", &target, "-F", field])
        .output()
        .expect("tmux display-message");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A Web tab that opens while the TUI is in live mode falls back to capture frames, since
/// the TUI's preview holds the pane's VT pipe. Taking control must make the real TUI give
/// the pipe up, so the same socket moves onto the grid.
#[test]
#[parallel]
fn test_web_claim_moves_the_socket_onto_the_tuis_released_pipe() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as Ws;

    require_tmux!();
    if !tmux_supports_vt_pipe() {
        eprintln!("Skipping test: tmux 3.4+ required for a VT pipe");
        return;
    }

    let mut h = TuiTestHarness::new("live_takeover_pipe");
    write_live_send_config(&h);
    let bin = h.install_path_command("fake-agent");
    std::fs::write(bin.join("fake-agent"), "#!/bin/sh\nsleep 300\n").expect("write sleeping agent");

    let project = h.project_path();
    let add = h.run_cli(&["add", project.to_str().unwrap(), "-t", "Takeover"]);
    assert!(
        add.status.success(),
        "aoe add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&h.run_cli_ok(&["list", "--json"])).expect("list json");
    let id = rows
        .iter()
        .find(|row| row["title"] == "Takeover")
        .and_then(|row| row["id"].as_str())
        .expect("session id")
        .to_string();
    // Started up front so the TUI preview holds a pipe before live mode is entered.
    h.run_cli_ok(&["session", "start", &id]);

    // A deadline only bounds failure, so the startup waits allow a cold start after a
    // build. The claim-to-grid wait below is bound by the daemon's re-arm window instead.
    const STARTUP: Duration = Duration::from_secs(30);
    let gate = h.home_path().join("vt-arm-gate");
    std::fs::create_dir(&gate).expect("create VT arm gate");
    std::fs::write(gate.join("attempt-1-release"), b"").expect("release the first VT arm");
    h.spawn_tui();
    let runtime_state = h.home_path().join("runtime-state");
    crate::harness::wait_until(
        STARTUP,
        Duration::from_millis(100),
        || match std::fs::read_to_string(&runtime_state) {
            Ok(state) if state == "ready" => Ok(()),
            last => Err(format!("runtime-state is {last:?}")),
        },
    );
    h.wait_for_timeout("Takeover", STARTUP);

    let socket = h.home_path().join("tmux.sock");
    let agent_session = list_sessions_on(&socket)
        .into_iter()
        .find(|name| name.starts_with("aoe_dev_") && !name.starts_with("aoe_e2e_"))
        .expect("agent tmux session exists");
    let adopted_path = gate.join("adopted-owner");
    let adopted_pipe = || {
        std::fs::read_to_string(&adopted_path)
            .map_err(|error| format!("TUI has not adopted a channel: {error}"))
            .and_then(|owner| {
                if owner.is_empty() {
                    Err("TUI has not recorded its pipe owner".to_owned())
                } else {
                    Ok(owner)
                }
            })
    };
    // Live mode replaces the preview pipe. Opening Web in between would claim the free pipe.
    let preview_pipe = crate::harness::wait_until(STARTUP, Duration::from_millis(50), adopted_pipe);
    h.send_keys("Enter");
    h.wait_for_timeout("LIVE", STARTUP);
    let tui_pipe = crate::harness::wait_until(STARTUP, Duration::from_millis(50), || {
        let adopted = adopted_pipe()?;
        let state = pane_field(
            &h,
            &agent_session,
            "#{@aoe_size_owner}|#{@aoe_vt_owner}|#{@aoe_vt_pipe_owner}|#{pane_pipe}",
        );
        let mut fields = state.split('|');
        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some(size), Some(lease), Some(pipe), Some("1"))
                if size.starts_with("tui-")
                    && lease == pipe
                    && lease == adopted
                    && lease != preview_pipe =>
            {
                Ok(lease.to_owned())
            }
            _ => Err(format!(
                "TUI has not adopted a new live VT pipe and size lock: {state:?}"
            )),
        }
    });

    let api = app_dir_in(h.home_path()).join("daemon/api.sock");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let stream = tokio::net::UnixStream::connect(&api)
            .await
            .expect("connect api.sock");
        let (mut ws, _) = tokio_tungstenite::client_async(
            format!("ws://localhost/sessions/{id}/live-ws"),
            stream,
        )
        .await
        .expect("live-ws upgrade");
        async fn until<S>(
            ws: &mut S,
            timeout: Duration,
            what: &str,
            mut done: impl FnMut(&serde_json::Value) -> bool,
        ) -> serde_json::Value
        where
            S: futures_util::Stream<Item = Result<Ws, tokio_tungstenite::tungstenite::Error>>
                + Unpin,
        {
            tokio::time::timeout(timeout, async {
                loop {
                    match ws.next().await {
                        Some(Ok(Ws::Text(text))) => {
                            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                            if done(&value) {
                                return value;
                            }
                        }
                        Some(Ok(_)) => {}
                        other => panic!("socket ended waiting for {what}: {other:?}"),
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        }

        ws.send(Ws::Text(r#"{"type":"resize","cols":80,"rows":24}"#.into()))
            .await
            .unwrap();
        // The capture loop announces the transport on its own task, so it may arrive before
        // or after the resize's size_owner reply.
        let (mut owner, mut fallback) = (None, None);
        until(
            &mut ws,
            Duration::from_secs(10),
            "size_owner and transport",
            |v| {
                match v["type"].as_str() {
                    Some("size_owner") if owner.is_none() => owner = Some(v.clone()),
                    Some("transport") if fallback.is_none() => fallback = Some(v.clone()),
                    _ => {}
                }
                owner.is_some() && fallback.is_some()
            },
        )
        .await;
        let (owner, fallback) = (owner.unwrap(), fallback.unwrap());
        assert_eq!(owner["is_owner"], false, "{owner}");
        assert_eq!(owner["owner"], "tui", "{owner}");
        assert_eq!(fallback["grid"], false, "{fallback}");
        assert_eq!(fallback["reason"], "pipe_owned", "{fallback}");

        ws.send(Ws::Text(r#"{"type":"claim"}"#.into()))
            .await
            .unwrap();
        // The claim queues the re-arm before it replies, so the grid transport can
        // arrive first. The daemon retries arming for twice the VT lease TTL.
        let (mut claimed, mut grid) = (false, None);
        until(
            &mut ws,
            Duration::from_secs(10),
            "claimed and grid transport",
            |v| {
                match v["type"].as_str() {
                    Some("size_owner") if v["is_owner"] == true => claimed = true,
                    Some("transport") if grid.is_none() => grid = Some(v.clone()),
                    _ => {}
                }
                claimed && grid.is_some()
            },
        )
        .await;
        let grid = grid.unwrap();
        assert_eq!(grid["grid"], true, "{grid}");
        // Read while the socket is open: closing it releases the daemon's pipe.
        let owner = pane_field(&h, &agent_session, "#{@aoe_vt_owner}");
        assert!(
            !owner.is_empty() && owner != tui_pipe,
            "the Web socket's grid must hold the pipe, not the TUI ({tui_pipe}); got {owner:?}"
        );
        // Keep the size owner alive until the TUI identifies it and renders the notice.
        h.wait_for_timeout("Web dashboard took control", Duration::from_secs(10));
        let _ = ws.close(None).await;
    });
}

/// Reading a history too deep for the grid captures only when the pane changes. A redrawn line
/// leaves the history as long as it was, so only the grid can tell.
#[test]
#[parallel]
fn a_redrawn_line_reaches_a_viewer_reading_a_history_too_deep_for_the_grid() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as Ws;

    require_tmux!();
    if !tmux_supports_vt_pipe() {
        eprintln!("Skipping test: tmux 3.4+ required for a VT pipe");
        return;
    }
    let mut h = TuiTestHarness::new_in_tmp("live_deep_reading");
    h.stop_daemon_on_drop();
    let bin = h.install_path_command("fake-agent");
    let gate = h.home_path().join("redraw");
    let agent = format!(
        r#"#!/bin/sh
seq 1 2100
until [ -e "{}" ]; do sleep 0.05; done
printf '\rREDRAWN'
sleep 300
"#,
        gate.display(),
    );
    std::fs::write(bin.join("fake-agent"), agent).expect("write agent");
    h.run_cli_ok(&["serve", "--core-only"]);
    let project = h.project_path();
    h.run_cli_ok(&["add", project.to_str().unwrap(), "-t", "Reading"]);
    let sessions = h.read_sessions();
    let row = crate::harness::session_by_title(&sessions, "Reading");
    let id = row["id"].as_str().expect("session id").to_string();
    h.run_cli_ok(&["session", "start", &id]);

    let api = app_dir_in(h.home_path()).join("daemon/api.sock");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let stream = tokio::net::UnixStream::connect(&api)
            .await
            .expect("connect");
        let url = format!("ws://localhost/sessions/{id}/live-ws");
        let (mut ws, _) = tokio_tungstenite::client_async(url, stream)
            .await
            .expect("upgrade");
        ws.send(Ws::Text(r#"{"type":"resize","cols":80,"rows":24}"#.into()))
            .await
            .unwrap();
        let mut transport = None;
        for (send, grid, text) in [
            (None, true, "2100"),
            (Some(r#"{"type":"window","lines":2200}"#), false, "2100"),
            (None, false, "REDRAWN"),
        ] {
            if let Some(send) = send {
                ws.send(Ws::Text(send.into())).await.unwrap();
            }
            if text == "REDRAWN" {
                std::fs::write(&gate, "").unwrap();
            }
            let seen = tokio::time::timeout(Duration::from_secs(30), async {
                while let Some(Ok(message)) = ws.next().await {
                    let Ws::Text(json) = message else { continue };
                    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
                    if value["type"] == "transport" {
                        transport = value["grid"].as_bool();
                    }
                    if transport == Some(grid) && json.contains(text) {
                        return true;
                    }
                }
                false
            })
            .await;
            assert_eq!(
                seen,
                Ok(true),
                "no {text} with grid={grid}, transport {transport:?}"
            );
        }
    });
}
