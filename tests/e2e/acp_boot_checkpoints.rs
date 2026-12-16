//! Boot seeds structured sessions from their control checkpoints instead of
//! replaying their logs (#6686).

use std::time::Duration;

use agent_of_empires::acp::{event_store::EventStore, state::Event};
use agent_of_empires::session::{Instance, Status, View};
use serial_test::parallel;

use crate::harness::{app_dir_in, wait_until, TuiTestHarness};

const SESSIONS: usize = 300;
const EVENTS: u64 = 200;

fn structured_row(h: &TuiTestHarness, title: &str) -> Instance {
    let mut row = Instance::new(title, h.project_path().to_str().unwrap());
    row.tool = "fake-agent".to_string();
    row.view = View::Structured;
    row.status = Status::Stopped;
    row
}

/// A finished turn of `EVENTS` events.
fn seed_log(store: &EventStore, id: &str) {
    for seq in 1..EVENTS {
        let chunk = Event::AgentMessageChunk {
            text: format!("chunk {seq}"),
            message_id: None,
        };
        store.record(id, seq, &chunk).unwrap();
    }
    let stopped = Event::Stopped {
        reason: "end_turn".into(),
        initiator: None,
    };
    store.record(id, EVENTS, &stopped).unwrap();
}

/// Sessions whose fold this log shows replayed from seq 0.
fn full_replays(log: &str) -> Vec<String> {
    log.lines()
        .filter(|l| {
            l.contains("hydrated a cold control fold") && l.contains("from_checkpoint=false")
        })
        .filter_map(|l| l.split("session=").nth(1))
        .filter_map(|rest| rest.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

fn session_count(port: u16) -> Result<usize, String> {
    let url = format!("http://127.0.0.1:{port}/api/sessions");
    let body: serde_json::Value = tokio::runtime::Runtime::new()
        .expect("tokio runtime")
        .block_on(async {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()?
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await
        })
        .map_err(|e| e.to_string())?;
    body["sessions"]
        .as_array()
        .map(Vec::len)
        .ok_or_else(|| format!("not a list: {body}"))
}

#[test]
#[parallel]
fn a_second_boot_seeds_from_checkpoints_without_replaying_logs() {
    let mut h = TuiTestHarness::new_in_tmp("acp_boot_checkpoints");
    h.stop_daemon_on_drop();
    h.set_env("AOE_LOG_LEVEL", "debug");
    let mut rows: Vec<Instance> = (0..SESSIONS)
        .map(|i| structured_row(&h, &format!("Boot{i}")))
        .collect();
    std::fs::write(h.sessions_path(), serde_json::to_vec(&rows).unwrap()).unwrap();
    let app_dir = app_dir_in(h.home_path());
    let store = EventStore::open(&app_dir.join("acp_events.db"), 0).unwrap();
    for row in &rows {
        seed_log(&store, &row.id);
    }

    // The first boot folds every log in the background and checkpoints it.
    h.start_daemon();
    wait_until(Duration::from_secs(120), Duration::from_millis(200), || {
        let done = store.checkpoint_heads().len();
        (done == SESSIONS)
            .then_some(())
            .ok_or(format!("{done} of {SESSIONS} sessions checkpointed"))
    });
    h.run_cli_ok(&["serve", "--stop"]);

    // A session added while the daemon was down has no checkpoint, so it replays.
    let control = structured_row(&h, "BootControl");
    seed_log(&store, &control.id);
    let control_id = control.id.clone();
    rows.push(control);
    std::fs::write(h.sessions_path(), serde_json::to_vec(&rows).unwrap()).unwrap();
    let debug_log = app_dir.join("debug.log");
    let offset = std::fs::metadata(&debug_log).map_or(0, |m| m.len()) as usize;

    let port = h.start_daemon();
    let listed = wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        session_count(port)
    });
    assert_eq!(listed, SESSIONS + 1);

    // Every second-boot fold logs before the seed task reports it finished.
    let second_boot = wait_until(Duration::from_secs(30), Duration::from_millis(200), || {
        let log = std::fs::read(&debug_log).map_err(|e| e.to_string())?;
        // A rotation since the first boot leaves only the second boot's lines.
        let second_boot = String::from_utf8_lossy(log.get(offset..).unwrap_or(&log)).into_owned();
        second_boot
            .contains("boot seed finished")
            .then_some(second_boot)
            .ok_or_else(|| "the boot seed task never finished".to_string())
    });
    assert_eq!(
        full_replays(&second_boot),
        [control_id],
        "only the control replays its log"
    );
}
