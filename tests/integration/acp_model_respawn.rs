//! A session's persisted model pick and pinned effort must be re-applied after
//! every handshake, not just on a fresh `session/new`.
//!
//! A worker respawn resumes the stored ACP session via `session/load`. The pick
//! travels to the adapter only as `AOE_AGENT_MODEL`, which claude-agent-acp
//! never reads: it resolves its model from `ANTHROPIC_MODEL`, `settings.model`
//! or the resumed transcript and re-asserts a settings pin inside
//! `session/load`, so every idle auto-stop, snooze expiry, daemon restart or
//! crash respawn silently dropped the pick. These tests drive the real
//! `AcpClient` against the test shim and assert the `session/set_config_option`
//! RPC fired with the pick on the load path and the fresh path, ran before the
//! effort, was skipped when the agent already reported the value, and did not
//! fail the spawn when the agent rejected it.

use std::path::PathBuf;
use std::time::Duration;

use crate::acp::acp_client::SpawnConfig;
use crate::acp::agent_registry::AgentSpec;
use crate::acp::state::Event;

use crate::server::managed::{shim_path, shim_ready, ManagedClient, ManagedScope};

fn spawn_config(
    shim: PathBuf,
    env: Vec<(String, String)>,
    stored_acp_session_id: Option<String>,
    default_model: Option<String>,
    default_effort: Option<String>,
) -> SpawnConfig {
    SpawnConfig {
        launch_lease: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        wrapper_substitution: None,
        agent_key: "claude".into(),
        tool: "claude".into(),
        spec: AgentSpec {
            command: crate::server::managed::shim_node()
                .expect("shim prerequisite")
                .to_string_lossy()
                .into_owned(),
            args: vec![shim.to_string_lossy().to_string()],
            description: "model-option shim".into(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        },
        cwd: std::env::temp_dir(),
        config_path: std::env::temp_dir(),
        additional_dirs: vec![],
        provider_env: env,
        host_environment: vec![],
        default_effort_explicit: default_effort.is_some(),
        default_model_config: Default::default(),
        default_effort,
        default_mode: None,
        default_model,
        socket_path: None,
        stored_acp_session_id,
        fork_from: None,
        seed_history_replay: false,
        prior_conversation: false,
        logged_subagents: Default::default(),
        generation: 0,
        artifact_dir: None,
        proxy: None,
        command_override: None,
        degraded: None,
        execution: None,
        adapter_compat: None,
        admitted: None,
        transcript_cli_agent: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    }
}

/// A prompt is only dispatched after the handshake completes, so a `Stopped`
/// proves any post-handshake config-option work already ran. Returns the
/// events seen before it.
async fn drive_one_turn(client: &mut ManagedClient) -> Vec<Event> {
    client.ready().await;
    client
        .send_prompt("hello", &[])
        .await
        .expect("send_prompt should reach the shim");
    let mut seen = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), client.next_event()).await {
            Ok(Some(Event::Stopped { .. })) => return seen,
            Ok(None) => panic!("ACP event stream closed before prompt completion"),
            Ok(Some(event)) => seen.push(event),
            Err(_) => continue,
        }
    }
    panic!("prompt did not complete after the handshake");
}

async fn await_config_calls(path: &std::path::Path, count: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(path).map_or(0, |record| record.lines().count()) < count {
        assert!(
            std::time::Instant::now() < deadline,
            "expected {count} config calls"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn shim_env(
    record_path: &std::path::Path,
    load_session: bool,
    thought_level: bool,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("SHIM_MODEL_OPTION".into(), "1".into()),
        (
            "SHIM_CONFIG_OPTION_RECORD_FILE".into(),
            record_path.to_string_lossy().to_string(),
        ),
    ];
    if load_session {
        env.push(("SHIM_LOAD_SESSION".into(), "1".into()));
    }
    if thought_level {
        env.push(("SHIM_THOUGHT_LEVEL".into(), "1".into()));
    }
    env
}

async fn run(scope: &mut ManagedScope, config: SpawnConfig, label: &str) -> Vec<Event> {
    let mut client = scope.spawn(config, label).await.expect("spawn shim");
    let events = drive_one_turn(&mut client).await;
    let _ = client.shutdown().await;
    events
}

async fn await_config_option(client: &mut ManagedClient, id: &str, value: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match client
                .next_event()
                .await
                .expect("actual live option response")
            {
                Event::ConfigOptionsUpdated { options }
                    if options
                        .iter()
                        .any(|option| option.id == id && option.current_value == value) =>
                {
                    break
                }
                Event::ConfigOptionSwitchFailed { reason, .. } => {
                    panic!("live option failed: {reason}")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("actual option publication precedes the new reset scope");
}

/// The persisted model and pinned effort are applied after every establish
/// path: the respawn shape resumes via `session/load` (the agent advertises
/// `loadSession` and we hand it a stored id), where both picks used to be lost,
/// and `session/new` applies each exactly once. An unpinned session sends no
/// config-option RPC at all, so it keeps the agent's own defaults.
#[tokio::test]
#[serial_test::serial]
async fn pinned_model_and_effort_applied_on_load_and_new() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            if let Err(reason) = shim_ready() {
                eprintln!("skipping: {reason}");
                return;
            }
            // (label, resume via load, model, effort, expected record line, exact count)
            let cases = [
                (
                    "model-load",
                    true,
                    Some("opus"),
                    None,
                    Some("model=opus"),
                    None,
                ),
                (
                    "model-new",
                    false,
                    Some("sonnet"),
                    None,
                    Some("model=sonnet"),
                    Some(1),
                ),
                (
                    "effort-load",
                    true,
                    None,
                    Some("high"),
                    Some("thought_level=high"),
                    None,
                ),
                (
                    "effort-new",
                    false,
                    None,
                    Some("high"),
                    Some("thought_level=high"),
                    Some(1),
                ),
                ("unpinned", true, None, None, None, None),
            ];
            for (label, load, model, effort, line, exact) in cases {
                let temp = scope.tempdir();
                let record_path = temp.path().join("config-option-calls.log");
                let config = spawn_config(
                    shim_path(),
                    shim_env(&record_path, load, effort.is_some() || model.is_none()),
                    (load && (model.is_some() || effort.is_some()))
                        .then(|| format!("stored-{label}")),
                    model.map(Into::into),
                    effort.map(Into::into),
                );
                run(scope, config, label).await;

                let recorded = std::fs::read_to_string(&record_path).unwrap_or_default();
                let Some(line) = line else {
                    assert!(recorded.trim().is_empty(), "{label}: {recorded:?}");
                    continue;
                };
                let count = recorded.lines().filter(|l| *l == line).count();
                match exact {
                    Some(exact) => assert_eq!(count, exact, "{label}: {recorded:?}"),
                    None => assert!(count > 0, "{label}: {recorded:?}"),
                }
            }
        })
    })
    .await;
}

/// When the handshake response already reports the persisted value, the
/// round-trip is skipped, so a resume with a matching model costs nothing extra.
#[tokio::test]
#[serial_test::serial]
async fn pinned_model_skipped_when_already_current() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            if let Err(reason) = shim_ready() {
                eprintln!("skipping: {reason}");
                return;
            }
            // Both rows in one run: "no model= line" is equally true of a session that
            // never reached the apply, or of the apply being gone, so the
            // differing-value row is what gives the equal-value row meaning. The
            // effort pin rides along as proof the post-handshake path ran at all.
            for (pin, expect_sent) in [("opus", true), ("default", false)] {
                let temp = scope.tempdir();
                let record_path = temp.path().join("config-option-calls.log");
                // The shim's initial `currentValue` is "default".
                let config = spawn_config(
                    shim_path(),
                    shim_env(&record_path, true, true),
                    Some("stored-model-session".into()),
                    Some(pin.into()),
                    Some("high".into()),
                );
                run(scope, config, "model-current").await;

                let recorded = std::fs::read_to_string(&record_path).unwrap_or_default();
                assert!(
                    recorded.lines().any(|line| line == "thought_level=high"),
                    "{pin}: the post-handshake apply path must have run (recorded: {recorded:?})"
                );
                assert_eq!(
                    recorded.lines().any(|line| line == format!("model={pin}")),
                    expect_sent,
                    "{pin}: a model the agent already reports must not be re-sent, and one \
         it does not report must be (recorded: {recorded:?})"
                );
            }
        })
    })
    .await;
}

/// A resumed session runs on its transcript's model, which after a provider
/// switch may be one the new provider does not serve. Dropping the pin leaves
/// it there; the `default` pin a switch writes moves it to the provider's own.
#[tokio::test]
#[serial_test::serial]
async fn default_pin_moves_a_resumed_session_off_its_transcript_model() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            if let Err(reason) = shim_ready() {
                eprintln!("skipping: {reason}");
                return;
            }
            for (pin, expect_reset) in [(Some("default"), true), (None, false)] {
                let temp = scope.tempdir();
                let record_path = temp.path().join("config-option-calls.log");
                let mut env = shim_env(&record_path, true, true);
                env.push(("SHIM_RESUMED_MODEL".into(), "opus".into()));
                let config = spawn_config(
                    shim_path(),
                    env,
                    Some("stored-transcript-session".into()),
                    pin.map(str::to_string),
                    Some("high".into()),
                );
                run(scope, config, "resumed-model").await;

                let recorded = std::fs::read_to_string(&record_path).unwrap_or_default();
                assert!(
                    recorded.lines().any(|line| line == "thought_level=high"),
                    "{pin:?}: the post-handshake apply path must have run (recorded: {recorded:?})"
                );
                assert_eq!(
                    recorded.lines().any(|line| line == "model=default"),
                    expect_reset,
                    "{pin:?}: recorded {recorded:?}"
                );
            }
        })
    })
    .await;
}

/// A value the agent rejects (a stale alias after an upgrade, a pick persisted
/// from another agent's namespace) warns and never fails the spawn: the session
/// still comes up and answers, on the agent's own model, and the user is told.
#[tokio::test]
#[serial_test::serial]
async fn rejected_model_does_not_fail_the_spawn() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            if let Err(reason) = shim_ready() {
                eprintln!("skipping: {reason}");
                return;
            }
            let temp = scope.tempdir();
            let record_path = temp.path().join("config-option-calls.log");
            let config = spawn_config(
                shim_path(),
                shim_env(&record_path, true, false),
                Some("stored-model-session".into()),
                Some("no-such-model".into()),
                None,
            );
            // `run` panics if the spawn errors or the prompt never completes.
            let events = run(scope, config, "model-rejected").await;

            let recorded = std::fs::read_to_string(&record_path).unwrap_or_default();
            assert!(
                recorded.lines().any(|line| line == "model=no-such-model"),
                "the re-assert must have been attempted (recorded: {recorded:?})"
            );
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    Event::ConfigOptionSwitchFailed { config_id, value, .. }
                        if config_id == "model" && value == "no-such-model"
                )),
                "a rejected re-assert must surface as a switch failure"
            );
        })
    })
    .await;
}

/// A conversation reset re-applies the model the user last picked, not the
/// one the worker was spawned with.
#[tokio::test]
#[serial_test::serial]
async fn reset_reapplies_the_live_model_pick() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            if let Err(reason) = shim_ready() {
                eprintln!("skipping: {reason}");
                return;
            }
            let temp = scope.tempdir();
            let record_path = temp.path().join("config-option-calls.log");
            // The reset path re-reads the effort id from the model switch's response
            // exactly as the handshake does, so it is driven with an effort pin and the
            // renaming shim: the post-reset effort must land on the id that response
            // advertised, not the one the pre-reset option list carried.
            let mut env = shim_env(&record_path, false, true);
            env.push(("SHIM_RENUMBER_ON_MODEL".into(), "1".into()));
            let config = spawn_config(
                shim_path(),
                env,
                None,
                Some("sonnet".into()),
                Some("high".into()),
            );
            let mut client = scope
                .spawn(config, "model-reset")
                .await
                .expect("spawn shim");
            drive_one_turn(&mut client).await;
            client
                .set_config_option("model", "opus", false, None)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match client
                        .next_event()
                        .await
                        .expect("live model switch publication")
                    {
                        Event::ConfigOptionsUpdated { options }
                            if options.iter().any(|option| {
                                option.id == "model" && option.current_value == "opus"
                            }) =>
                        {
                            break
                        }
                        Event::ConfigOptionSwitchFailed { reason, .. } => {
                            panic!("live model switch failed: {reason}")
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("actual model switch settles before Fresh revokes its Current scope");
            client.reset_session("/clear").await.unwrap();
            await_config_calls(&record_path, 5).await;
            let _ = client.shutdown().await;

            let recorded = std::fs::read_to_string(&record_path).unwrap_or_default();
            let models: Vec<&str> = recorded
                .lines()
                .filter(|line| line.starts_with("model="))
                .collect();
            assert_eq!(
    models,
    ["model=sonnet", "model=opus", "model=opus"],
    "a reset must re-apply the live pick, not the spawn-time model (recorded: {recorded:?})"
);
            // `session/new` restores the default id, so the pre-reset rename is undone
            // and the reset's own switch renames it again: the last effort line is the
            // one the reset applied.
            assert_eq!(
                recorded
                    .lines()
                    .rfind(|line| line.starts_with("thought_level")),
                Some("thought_level_v2=high"),
                "the reset must resolve the effort id from its own model switch \
     (recorded: {recorded:?})"
            );
        })
    })
    .await;
}

/// A reset re-sends the model_config toggles at their live value, not the
/// spawn-time one.
#[tokio::test]
#[serial_test::serial]
async fn reset_reapplies_the_live_model_config_pick() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            if let Err(reason) = shim_ready() {
                eprintln!("skipping: {reason}");
                return;
            }
            let temp = scope.tempdir();
            let record_path = temp.path().join("config-option-calls.log");
            let mut env = shim_env(&record_path, false, false);
            env.push(("SHIM_MODEL_CONFIG".into(), "1".into()));
            let mut config = spawn_config(shim_path(), env, None, Some("opus".into()), None);
            config.default_model_config = [("fast".to_string(), "on".to_string())].into();
            let mut client = scope
                .spawn(config, "model-config-reset")
                .await
                .expect("spawn shim");
            drive_one_turn(&mut client).await;
            // A snapshot can report the value before the original pick is settled.
            for (id, value) in [("fast", "off"), ("ultracode", "on")] {
                let mut publications = client.subscribe_publications();
                let correlation = client.set_config_option(id, value, true, None).await.unwrap();
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let frame = publications.recv().await.expect("live pick ACK stream");
                        if frame.session_id == client.id
                            && frame.operation.is_some_and(|operation| {
                                operation.correlation == correlation
                                    && operation.outcome
                                        == Some(crate::acp::protocol::AcpOriginalRequestResult::Succeeded)
                            })
                        {
                            break;
                        }
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("the exact pick {id}={value} did not settle"));
                await_config_option(&mut client, id, value).await;
            }
           let before_reset = std::fs::read_to_string(&record_path).unwrap();
           let (model_response, model_response_seen) = tokio::sync::oneshot::channel();
           let (publish_model, wait_to_publish) = tokio::sync::oneshot::channel();
           let (contended, contention_seen) = tokio::sync::oneshot::channel();
           let connection = client.actual().test_connection_state();
           assert!(connection.test_default_publish.lock().unwrap()
               .replace((model_response, wait_to_publish)).is_none());
           let contention = async {
               tokio::time::timeout(Duration::from_secs(10), model_response_seen)
                   .await.expect("correlated reset-model response").unwrap();
               let registry = crate::process::worker_registry::registry_lock_until(
                   &client.id,
                   tokio::time::Instant::now() + Duration::from_secs(3),
               ).await.expect("retain registry exclusion between reset defaults");
               assert!(connection.test_prompt_admission_busy.lock().unwrap()
                   .replace(contended).is_none());
               publish_model.send(()).unwrap();
               tokio::time::timeout(Duration::from_secs(10), contention_seen)
                   .await.expect("next default waits on actual registry contention").unwrap();
               drop(registry);
           };
           let (outcome, ()) = tokio::join!(client.reset_session("/clear"), contention);
           let outcome = outcome.unwrap();
           assert!(
               matches!(outcome, crate::acp::acp_client::ResetSessionOutcome::Reset { .. }),
               "{outcome:?}"
           );
           let options = tokio::time::timeout(Duration::from_secs(10), async {
               let mut options = None;
               loop {
                   match client.next_event().await.expect("reset remains observable") {
                       Event::ConfigOptionsUpdated { options: current } => options = Some(current),
                       Event::Stopped { reason, .. } if reason == "session_reset" => {
                           break options.expect("reset must publish its configuration");
                       }
                       Event::AgentStartupError { message, .. }
                       | Event::PromptRuntimeError { message, .. } => panic!("reset failed: {message}"),
                       _ => {}
                   }
               }
           })
           .await
           .expect("reset settled with its Native config");
            let recorded = std::fs::read_to_string(&record_path).unwrap_or_default();
            let reset_calls = recorded.strip_prefix(&before_reset).unwrap();
            for (id, value) in [("model", "opus"), ("fast", "off"), ("ultracode", "on")] {
                assert!(
                    options.iter().any(|option| option.id == id && option.current_value == value),
                    "reset must retain {id}={value}: {options:?}; adapter calls since reset: {reset_calls:?}",
                );
            }
            client.shutdown().await.unwrap();
            assert!(
                reset_calls.lines().any(|line| line == "ultracode=on"),
                "reset must restore ultracode (recorded: {recorded:?})",
            );
            assert!(
                !reset_calls.lines().any(|line| line == "fast=on"),
                "reset must not restore the superseded fast pin (recorded: {recorded:?})",
            );
        })
    })
    .await;
}

/// A toggle turned off after one reset must stay off on the next one.
#[tokio::test]
#[serial_test::serial]
async fn second_reset_keeps_a_toggle_turned_off_after_the_first() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            if let Err(reason) = shim_ready() {
                eprintln!("skipping: {reason}");
                return;
            }
            let temp = scope.tempdir();
            let record_path = temp.path().join("config-option-calls.log");
            let mut env = shim_env(&record_path, false, false);
            env.push(("SHIM_MODEL_CONFIG".into(), "1".into()));
            let mut config = spawn_config(shim_path(), env, None, Some("opus".into()), None);
            config.default_model_config = [
                ("fast".to_string(), "on".to_string()),
                ("ultracode".to_string(), "on".to_string()),
            ]
            .into();
            let mut client = scope
                .spawn(config, "model-config-second-reset")
                .await
                .expect("spawn shim");
            drive_one_turn(&mut client).await;
            async fn reset_toggle_value(client: &mut ManagedClient) -> String {
                let outcome = client.reset_session("/clear").await.unwrap();
                assert!(
                    matches!(
                        outcome,
                        crate::acp::acp_client::ResetSessionOutcome::Reset { .. }
                    ),
                    "{outcome:?}"
                );
                tokio::time::timeout(Duration::from_secs(10), async {
                    let mut value = None;
                    loop {
                        match client.next_event().await.expect("reset remains observable") {
                            Event::ConfigOptionsUpdated { options } => {
                                value = options
                                    .into_iter()
                                    .find(|option| option.id == "ultracode")
                                    .map(|option| option.current_value);
                            }
                            Event::Stopped { reason, .. } if reason == "session_reset" => {
                                break value.expect("Fresh must advertise the ultracode toggle");
                            }
                            Event::AgentStartupError { message, .. }
                            | Event::PromptRuntimeError { message, .. } => {
                                panic!("reset failed: {message}");
                            }
                            Event::AcpConnectionUnavailable { .. } => {
                                panic!("reset lost its actual Native");
                            }
                            _ => {}
                        }
                    }
                })
                .await
                .expect("the original reset terminal is durably published after its settings")
            }

            assert_eq!(reset_toggle_value(&mut client).await, "on");

            let mut acknowledgements = client.subscribe_publications();
            let correlation = client
                .set_config_option("ultracode", "off", true, None)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let frame = acknowledgements.recv().await.expect("live pick ACK stream");
                    if frame.session_id != client.id
                        || frame.operation.map(|operation| operation.correlation)
                            != Some(correlation)
                    {
                        continue;
                    }
                    match frame.event.as_ref() {
                        Event::ConfigOptionsUpdated { options }
                            if options.iter().any(|option| {
                                option.id == "ultracode" && option.current_value == "off"
                            }) =>
                        {
                            assert_eq!(
                                frame.operation.and_then(|operation| operation.outcome),
                                Some(crate::acp::protocol::AcpOriginalRequestResult::Succeeded)
                            );
                            break;
                        }
                        Event::ConfigOptionSwitchFailed { reason, .. } => {
                            panic!("the exact live pick failed: {reason}");
                        }
                        other => panic!("unexpected exact live pick outcome: {other:?}"),
                    }
                }
            })
            .await
            .expect("the exact off pick settles before the second Fresh revokes its scope");
            await_config_option(&mut client, "ultracode", "off").await;
            let before_reset = std::fs::read_to_string(&record_path).unwrap();
            assert_eq!(reset_toggle_value(&mut client).await, "off");
            client.shutdown().await.unwrap();

            let recorded = std::fs::read_to_string(&record_path).unwrap();
            let second_reset_calls = recorded.strip_prefix(&before_reset).unwrap();
            assert!(
                !second_reset_calls
                    .lines()
                    .any(|line| line == "ultracode=on"),
                "the second reset must not turn ultracode back on (recorded: {recorded:?})"
            );
        })
    })
    .await;
}

/// The reason the model is applied first, and the reason its response is read
/// back: an adapter may rebuild its option set around the switch. A client that
/// kept the establish-time id addresses an option that no longer exists, and
/// the effort pin is silently lost on every respawn. The shim's id is otherwise
/// fixed, so nothing else here would notice.
#[tokio::test]
#[serial_test::serial]
async fn effort_id_is_re_read_from_the_model_switch_response() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            if let Err(reason) = shim_ready() {
                eprintln!("skipping: {reason}");
                return;
            }
            let temp = scope.tempdir();
            let record_path = temp.path().join("config-option-calls.log");
            let mut env = shim_env(&record_path, true, true);
            env.push(("SHIM_RENUMBER_ON_MODEL".into(), "1".into()));
            let config = spawn_config(
                shim_path(),
                env,
                Some("stored-model-session".into()),
                Some("opus".into()),
                Some("high".into()),
            );
            run(scope, config, "model-renumber").await;

            let recorded = std::fs::read_to_string(&record_path).expect("record file");
            assert!(recorded.lines().any(|line| line == "thought_level_v2=high"),
                "the effort must use the id the switch response advertised (recorded: {recorded:?})");
            let lines: Vec<&str> = recorded.lines().collect();
            let model_at = lines.iter().position(|line| *line == "model=opus");
            let effort_at = lines.iter().position(|line| line.starts_with("thought_level"));
            assert!(matches!((model_at, effort_at), (Some(model), Some(effort)) if model < effort),
                "model must be applied before the effort (recorded: {recorded:?})");
        })
    }).await;
}

/// Live model toggles follow the actual advertised model and effort options.
#[tokio::test]
#[serial_test::serial]
async fn model_config_picks_reapplied_after_model_and_effort() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            if let Err(reason) = shim_ready() {
                eprintln!("skipping: {reason}");
                return;
            }
            let cases = [
                (
                    "opus",
                    vec![
                        "model=opus",
                        "thought_level=high",
                        "fast=on",
                        "ultracode=on",
                    ],
                ),
                (
                    "sonnet",
                    vec!["model=sonnet", "thought_level=high", "fast=on"],
                ),
            ];
            for (model, expected) in cases {
                let temp = scope.tempdir();
                let record_path = temp.path().join("config-option-calls.log");
                let mut env = shim_env(&record_path, true, true);
                env.push(("SHIM_MODEL_CONFIG".into(), "1".into()));
                let mut config = spawn_config(
                    shim_path(),
                    env,
                    Some("stored-model-config-session".into()),
                    Some(model.into()),
                    Some("high".into()),
                );
                config.default_model_config = [("fast", "on"), ("ultracode", "on")]
                    .into_iter()
                    .map(|(id, value)| (id.to_string(), value.to_string()))
                    .collect();
                run(scope, config, "model-config").await;
                let recorded = std::fs::read_to_string(&record_path).expect("record file");
                assert_eq!(
                    recorded.lines().collect::<Vec<_>>(),
                    expected,
                    "{model}: recorded {recorded:?}"
                );
            }
        })
    })
    .await;
}
