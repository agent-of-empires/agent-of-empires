//! Real owned adapters at the sandbox establishment's durable publication boundaries.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path as SessionPath, State};
use axum::response::IntoResponse;
use axum::Json;
use serde_json::{json, Value};

use super::acp_sandbox::test_support::construction_runtime;
use super::managed::{with_managed, ManagedClient, ManagedScope, NativePeer};
use super::test_support as support;
use super::AppState;
use crate::acp::acp_client::SpawnConfig;
use crate::acp::establishment::{AcpEstablishment, EstablishmentDispatch, SandboxSwitchPhase};
use crate::acp::event_store::EventStore;
use crate::session::{ContainerRuntimeName, Instance, ResumeIntent, Storage, View};

const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SOURCE: &str = "atomic-switch-source-conversation";
const TARGET: &str = "atomic-switch-target-conversation";
const DEADLINE: Duration = Duration::from_secs(30);

struct Source {
    client: ManagedClient,
    native: NativePeer,
    before: Instance,
    root: PathBuf,
    _auth: crate::session::test_support::EnvGuard,
}

fn durable_row(id: &str) -> Instance {
    Storage::open_unwatched("test")
        .unwrap()
        .load_instances_complete()
        .unwrap()
        .into_iter()
        .find(|row| row.id == id)
        .expect("the actual durable session row")
}

fn reopen_journal() -> Arc<EventStore> {
    // ManagedScope opens this file, not the daemon's default event database.
    let path = PathBuf::from(std::env::var_os("HOME").unwrap()).join("managed-events.db");
    assert!(
        path.is_file(),
        "reopen the existing managed journal, never a new database"
    );
    Arc::new(EventStore::open(&path, 1000, Default::default()).unwrap())
}

fn peer(
    scope: &mut ManagedScope,
    root: &Path,
    project: &Path,
    agent: &str,
    sentinel: &str,
    respond: impl FnMut(&Value) -> Option<Value> + Send + 'static,
) -> (SpawnConfig, NativePeer) {
    let (mut config, native) = scope.native_peer(project.into(), agent, "claude", respond);
    // Do not overlay a host Node command: production must build the sandbox exec,
    // freeze that exact guest, and bind its real owned runner before the RPC.
    let command = if agent == "codex" {
        "codex-acp"
    } else {
        "claude-agent-acp"
    };
    config.spec.command = command.into();
    config.spec.args.clear();
    if !root.join("bin/container").exists() {
        // The detached adapter must use the same fake Docker as sandbox preparation.
        let path = std::env::join_paths(std::iter::once(root.join("bin")).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap()
        .into_string()
        .unwrap();
        config.host_environment.push(("PATH".into(), path));
    }
    let wrapper = PathBuf::from(std::env::var_os("AOE_ACP_ADAPTERS_DIR").unwrap()).join(command);
    let quote = |path: &Path| crate::session::environment::shell_escape(&path.to_string_lossy());
    let adapter = root.join("provider-adapter");
    std::fs::write(
        &adapter,
        format!(
            "#!/bin/sh\nresource=$1; shift\nprintf '%s' '{sentinel}' > \"$resource/adapter-sentinel\"\nexec {} \"$@\"\n",
            quote(&wrapper),
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
    (config, native)
}

fn initialize(request: &Value) -> Value {
    json!({"jsonrpc":"2.0","id":request["id"],"result":{
        "protocolVersion":1,"agentCapabilities":{"loadSession":true}
    }})
}

async fn start_source(
    scope: &mut ManagedScope,
    root: &Path,
    kind: ContainerRuntimeName,
    force_vertex: bool,
) -> Source {
    crate::session::config::update_config(|settings| {
        settings.sandbox.container_runtime = kind;
        if force_vertex {
            // Match explicit Vertex inputs without saving Vertex as the source pick.
            settings.sandbox.environment = vec![
                "CLAUDE_CODE_USE_VERTEX=1".into(),
                "CLAUDE_CODE_USE_BEDROCK=".into(),
            ];
        }
    })
    .unwrap();
    scope.save_environment(&[
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
        "DOCKER_TLS",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CERT_PATH",
        "SHELL",
    ]);
    std::env::set_var("DOCKER_HOST", "unix:///var/run/docker.sock");
    for key in [
        "DOCKER_CONTEXT",
        "DOCKER_TLS",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CERT_PATH",
    ] {
        std::env::remove_var(key);
    }
    std::env::set_var("SHELL", "/bin/sh");
    let auth = crate::session::test_support::unset_claude_auth_routes();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let claude = home.join(".claude");
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(
        claude.join(".credentials.json"),
        crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2),
    )
    .unwrap();
    if kind == ContainerRuntimeName::AppleContainer {
        std::os::unix::fs::symlink(root.join("bin/docker"), root.join("bin/container")).unwrap();
    }
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let mut row = Instance::new("atomic switch original", project.to_str().unwrap());
    row.source_profile = "test".into();
    row.runtime = View::Structured;
    row.agent_name = Some("claude".into());
    // A selected retained conversation, not forged Applied/readiness authority.
    // Its initial Load and all sandbox preparation below are real.
    row.resume_intent = ResumeIntent::Use(SOURCE.into());
    let mut sandbox = crate::session::test_support::sandbox_fixture();
    sandbox.image = "fixture:atomic-switch".into();
    sandbox.container_name = crate::containers::DockerContainer::generate_name(&row.id);
    sandbox.container_id = None;
    sandbox.container_workdir = None;
    row.sandbox_info = Some(sandbox);
    let old = if kind == ContainerRuntimeName::AppleContainer {
        crate::session::test_support::admit_sandbox_store(&row);
        row.sandbox_info.as_ref().unwrap().container_name.clone()
    } else {
        OLD.into()
    };
    std::fs::write(root.join("next-id"), &old).unwrap();
    let id = row.id.clone();
    scope.state.instances.write().await.push(row);
    support::seed_native_rows_for_test(&scope.state).await;
    let (config, native) = peer(scope, root, &project, "claude", "source", |request| {
        Some(match request["method"].as_str().unwrap() {
            "initialize" => initialize(request),
            "session/load" => {
                assert_eq!(request["params"]["sessionId"], SOURCE);
                json!({"jsonrpc":"2.0","id":request["id"],"result":{}})
            }
            method => panic!("initial sandboxed source unexpectedly issued {method}"),
        })
    });
    let events = scope.bind_external_launch(&id, config);
    let response = tokio::time::timeout(
        DEADLINE,
        super::api::spawn_acp(
            State(scope.state.clone()),
            SessionPath(id.clone()),
            Ok(Json(serde_json::from_value(json!({})).unwrap())),
        ),
    )
    .await
    .expect("source: ordinary Start reached the managed sandbox adapter")
    .into_response();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        status.is_success(),
        "source Start {status}: {}",
        String::from_utf8_lossy(&body)
    );
    let client = scope.observe_external_resume(id.clone(), events).await;
    client.ready().await;
    let before = durable_row(&id);
    assert!(
        before.is_sandboxed(),
        "source was sandboxed before its first dispatch"
    );
    assert!(matches!(
        before.acp_establishment,
        Some(AcpEstablishment::Applied { .. })
    ));
    assert!(
        before.staged_sandbox_switch.is_none(),
        "ordinary Start is not a switch"
    );
    assert_eq!(before.acp_session_id.as_deref(), Some(SOURCE));
    let pin = before
        .sandbox_pin
        .as_ref()
        .expect("source Start saved its actual runtime pin");
    assert_eq!(pin.container_id, old);
    let resource = root.join("resources").join(&old);
    assert_eq!(
        std::fs::read_to_string(resource.join("adapter-sentinel")).unwrap(),
        "source"
    );
    assert_eq!(
        std::fs::read_to_string(resource.join("adapter-workdir"))
            .unwrap()
            .trim(),
        before
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_workdir
            .as_deref()
            .unwrap()
    );
    assert_eq!(native.requests(), ["initialize", "session/load"]);
    Source {
        client,
        native,
        before,
        root: root.into(),
        _auth: auth,
    }
}

fn assert_guests(source: &Source, target: &str) {
    for (id, sentinel) in [
        (
            source
                .before
                .sandbox_pin
                .as_ref()
                .unwrap()
                .container_id
                .as_str(),
            "source",
        ),
        (target, "target"),
    ] {
        let guest = source.root.join("resources").join(id);
        assert!(guest.is_dir(), "the crash must keep exact guest {id}");
        assert_eq!(
            std::fs::read_to_string(guest.join("adapter-sentinel")).unwrap(),
            sentinel
        );
        assert_eq!(
            std::fs::read_to_string(guest.join("adapter-workdir"))
                .unwrap()
                .trim(),
            source
                .before
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_workdir
                .as_deref()
                .unwrap()
        );
    }
    assert_eq!(
        std::fs::read_dir(source.root.join("resources"))
            .unwrap()
            .count(),
        2,
        "neither a rollback nor an unrelated guest may replace the staged pair"
    );
}

async fn reopen_state(row: Instance, journal: Arc<EventStore>) -> Arc<AppState> {
    let state = support::build_test_app_state_impl_with_event_store(
        vec![row],
        Vec::new(),
        Vec::new(),
        None,
        Some(journal),
        |_| {},
        |supervisor| supervisor,
    );
    support::refresh_canonical_metadata_for_test(&state).await;
    state
}

fn codex_target(scope: &mut ManagedScope, source: &Source) -> (SpawnConfig, NativePeer) {
    peer(
        scope,
        &source.root,
        Path::new(&source.before.project_path),
        "codex",
        "target",
        |request| {
            Some(match request["method"].as_str().unwrap() {
                "initialize" => initialize(request),
                "session/new" => {
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessionId":TARGET}})
                }
                method => panic!("switch target unexpectedly issued {method}"),
            })
        },
    )
}

const VERTEX_INPUTS: [(&str, &str); 2] = [
    ("CLAUDE_CODE_USE_VERTEX", "1"),
    ("CLAUDE_CODE_USE_BEDROCK", ""),
];

fn assert_vertex_inputs(root: &Path, guest: &str, present: bool) {
    let env = std::fs::read_to_string(root.join("resources").join(guest).join("env")).unwrap();
    for (key, value) in VERTEX_INPUTS {
        let held = env.lines().rev().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name == key).then_some(value)
        });
        assert_eq!(
            held,
            present.then_some(value),
            "effective guest input {key}"
        );
    }
}

async fn crash_cut(
    scope: &mut ManagedScope,
    root: &Path,
    phase: &'static str,
    changed_owner: bool,
    probe_failure: bool,
) {
    let source = start_source(scope, root, ContainerRuntimeName::Docker, true).await;
    assert_vertex_inputs(root, OLD, true);
    // The guest retains the inputs from its real Start. The target plan drops them.
    crate::session::config::update_config(|settings| settings.sandbox.environment.clear()).unwrap();
    let id = source.before.id.clone();
    let state = scope.state.clone();
    let original_owner = source.client.lease.spawned_runner().unwrap();
    let frontier = state.acp_event_store.highest_seq(&id).unwrap();
    std::fs::write(root.join("next-id"), NEW).unwrap();
    let (config, replacement) = codex_target(scope, &source);
    let _events = scope.bind_external_launch(&id, config);
    let mut gate = crate::acp::event_sender::install_sandbox_switch_crash_gate_for_test(&id, phase);
    let mut request = Box::pin(super::api::switch_for_test(
        state.clone(),
        id.clone(),
        "agent",
        "codex",
    ));
    tokio::time::timeout(DEADLINE, async {
        tokio::select! {
            result = &mut request => {
                let status = result.status();
                let body = axum::body::to_bytes(result.into_body(), usize::MAX).await.unwrap();
                panic!("{phase}: switch ended before the actual checkpoint cut: {status}: {}", String::from_utf8_lossy(&body));
            }
            arrived = &mut gate.arrived => arrived.expect("checkpoint gate sender"),
        }
    }).await.unwrap_or_else(|_| panic!(
        "{phase}: checkpoint cut not reached; source RPCs={:?}; target RPCs={:?}; runtime calls={}",
        source.native.requests(), replacement.requests(),
        std::fs::read_to_string(root.join("calls")).unwrap(),
    ));

    let row = durable_row(&id);
    let stage = row
        .staged_sandbox_switch
        .as_ref()
        .expect("actual durable staged dispatch");
    let target = stage.target.as_ref().expect("actual built replacement");
    let launch = target.launch.as_ref().expect("birth bound before dispatch");
    let predecessor = stage.predecessor.as_ref().expect("recorded original guest");
    assert_eq!(predecessor.id, OLD);
    assert_eq!(target.pin.container_id, NEW);
    assert_eq!(target.guest.id, NEW);
    assert_ne!(launch.owner, original_owner);
    assert_eq!(replacement.requests(), ["initialize", "session/new"]);
    assert_eq!(source.native.requests(), ["initialize", "session/load"]);
    assert_guests(&source, NEW);
    assert_vertex_inputs(root, OLD, true);
    assert_vertex_inputs(root, NEW, false);
    let journal = reopen_journal();
    let (receipt, seal) = journal
        .sealed_sandbox_switch_receipt(&id)
        .expect("reopen the actual durable original success seal");
    assert_eq!(receipt.attempt.as_ref(), stage.attempt.as_ref());
    assert_eq!(receipt.owner, launch.owner);
    assert_eq!(receipt.session_id(), Some(TARGET));
    assert!(
        journal
            .replay_from(&id, frontier)
            .unwrap()
            .iter()
            .all(|stored| !matches!(
                stored.event.as_ref(),
                crate::acp::Event::AcpSessionAssigned {
                    connection_ready: true,
                    ..
                }
            )),
        "the gate precedes success publication, not just the HTTP response"
    );
    if phase == "saved" {
        assert_eq!(row.acp_session_id.as_deref(), Some(TARGET));
        assert_eq!(
            row.acp_establishment,
            Some(AcpEstablishment::Applied {
                attempt_id: stage.attempt.id
            })
        );
        assert_eq!(
            row.sandbox_pin.as_ref(),
            Some(&target.pin),
            "Applied may never reopen with its predecessor's sandbox pin"
        );
        assert_eq!(row.sandbox_info.as_ref(), Some(&target.info));
        assert_eq!(stage.phase, SandboxSwitchPhase::Committed);
        assert!(row.unsaved_container.is_none());
        journal
            .certified_attach_store(
                &row,
                &Storage::open_unwatched("test").unwrap(),
                &receipt.owner,
            )
            .expect("reopened retained certification uses the complete replacement pair");
    } else {
        assert_eq!(stage.phase, SandboxSwitchPhase::Staged);
        assert_eq!(row.sandbox_pin, source.before.sandbox_pin);
        assert_eq!(row.sandbox_info, source.before.sandbox_info);
        assert!(matches!(
            row.acp_establishment,
            Some(AcpEstablishment::Pending {
                dispatch: Some(
                    EstablishmentDispatch::MayHaveIssued
                        | EstablishmentDispatch::MayHaveIssuedBy(_)
                ),
                ..
            })
        ));
        assert!(
            journal
                .certified_attach_store(
                    &row,
                    &Storage::open_unwatched("test").unwrap(),
                    &receipt.owner
                )
                .is_err(),
            "a seal alone cannot attach the pending target through the old sandbox"
        );
    }
    eprintln!(
        "{phase} checkpoint: predecessor={}, target={}, durable pin={}, stage={:?}",
        predecessor.id,
        target.guest.id,
        row.sandbox_pin.as_ref().unwrap().container_id,
        stage.phase,
    );
    // End the HTTP future before unblocking the fault. The phase stays armed
    // through original producer detachment, so retries cannot erase the cut.
    if probe_failure {
        std::fs::write(root.join("deny-inspect"), "").unwrap();
    }
    drop(request);
    gate.release.send(()).unwrap();
    state.acp_supervisor.detach_all().await;
    state.runtime.work.drain().await;
    drop(gate);

    let mut reopened = durable_row(&id);
    if changed_owner {
        // A real, different runner birth is not authority for this receipt.
        // The source owner was physically retired by the switch; this is a
        // stale-owner corruption control, never a fabricated live-absence proof.
        let storage = Storage::open_unwatched("test").unwrap();
        storage
            .update_complete(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                row.staged_sandbox_switch
                    .as_mut()
                    .unwrap()
                    .target
                    .as_mut()
                    .unwrap()
                    .launch
                    .as_mut()
                    .unwrap()
                    .owner = original_owner;
                Ok(())
            })
            .unwrap();
        reopened = durable_row(&id);
        let before = reopened.clone();
        let mut candidate = reopened.clone();
        assert!(candidate
            .commit_acp_establishment(&storage, &receipt, &seal, receipt.attempt.context)
            .is_err());
        assert_eq!(
            durable_row(&id).staged_sandbox_switch,
            before.staged_sandbox_switch
        );
    }
    let restored = reopen_state(reopened.clone(), journal).await;
    super::acp_reconciler::recover_startup_sandbox_switches(&restored).await;
    restored.runtime.work.drain().await;
    if probe_failure {
        let retained = durable_row(&id);
        assert_eq!(retained.acp_establishment, reopened.acp_establishment);
        assert_eq!(
            retained.staged_sandbox_switch,
            reopened.staged_sandbox_switch
        );
        assert_eq!(retained.sandbox_pin, source.before.sandbox_pin);
        assert_guests(&source, NEW);
        let (retained_receipt, _) = reopen_journal().sealed_sandbox_switch_receipt(&id).unwrap();
        assert_eq!(
            retained_receipt, receipt,
            "a failed engine probe cannot consume the original replay/receipt"
        );
        std::fs::remove_file(root.join("deny-inspect")).unwrap();
        super::acp_reconciler::recover_startup_sandbox_switches(&restored).await;
        restored.runtime.work.drain().await;
    }
    let recovered = durable_row(&id);
    if changed_owner {
        assert_eq!(recovered.acp_establishment, reopened.acp_establishment);
        assert_eq!(recovered.sandbox_pin, source.before.sandbox_pin);
        assert_eq!(
            recovered.staged_sandbox_switch,
            reopened.staged_sandbox_switch
        );
        assert!(restored.acp_supervisor.take_respawn_requests().is_empty());
    } else {
        assert_eq!(recovered.acp_session_id.as_deref(), Some(TARGET));
        assert_eq!(recovered.sandbox_pin.as_ref().unwrap().container_id, NEW);
        assert!(matches!(
            recovered.acp_establishment,
            Some(AcpEstablishment::Applied { .. })
        ));
        if phase == "sealed" {
            assert_eq!(
                recovered.staged_sandbox_switch.as_ref().unwrap().phase,
                SandboxSwitchPhase::Committed
            );
            assert_guests(&source, NEW);
        }
    }
    assert_eq!(
        replacement.requests(),
        ["initialize", "session/new"],
        "metadata recovery cannot issue a second RPC"
    );
    restored.shutdown.cancel();
    if changed_owner {
        // Undo only the injected corruption, after the rejection and reopen assertions.
        // Strict managed teardown still checkpoints the actual captured runner.
        Storage::open_unwatched("test")
            .unwrap()
            .update_complete(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                assert_eq!(row.staged_sandbox_switch, recovered.staged_sandbox_switch);
                row.staged_sandbox_switch
                    .as_mut()
                    .unwrap()
                    .target
                    .as_mut()
                    .unwrap()
                    .launch
                    .as_mut()
                    .unwrap()
                    .owner = launch.owner;
                Ok(())
            })
            .unwrap();
    }
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_docker_compatible_agent_switch_reuses_guest() {
    let (runtime, _path) = construction_runtime();
    let root = runtime.path().to_owned();
    with_managed(move |scope| {
        Box::pin(async move {
            let source = start_source(scope, &root, ContainerRuntimeName::Docker, false).await;
            let id = source.before.id.clone();
            let (config, target) = codex_target(scope, &source);
            let _events = scope.bind_external_launch(&id, config);
            std::fs::write(root.join("next-id"), NEW).unwrap();
            std::fs::write(root.join("calls"), "").unwrap();
            let response = tokio::time::timeout(
                DEADLINE,
                super::api::switch_for_test(scope.state.clone(), id.clone(), "agent", "codex"),
            )
            .await
            .expect("compatible Docker switch reaches session/new");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(
                status.is_success(),
                "reuse {status}: {}",
                String::from_utf8_lossy(&body)
            );
            let row = durable_row(&id);
            assert_eq!(row.acp_session_id.as_deref(), Some(TARGET));
            assert_eq!(row.sandbox_pin, source.before.sandbox_pin);
            assert!(row.staged_sandbox_switch.is_none());
            assert_eq!(target.requests(), ["initialize", "session/new"]);
            let calls = std::fs::read_to_string(root.join("calls")).unwrap();
            assert!(
                !calls.lines().any(|call| matches!(
                    call.split_whitespace().next(),
                    Some("run" | "stop" | "rename" | "rm")
                )),
                "compatible switch must not replace its guest: {calls}"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("resources").join(OLD).join("adapter-sentinel"))
                    .unwrap(),
                "target"
            );
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_saved_before_publication_reopens_complete_pair() {
    let (runtime, _path) = construction_runtime();
    let root = runtime.path().to_owned();
    with_managed(move |scope| {
        Box::pin(async move { crash_cut(scope, &root, "saved", false, false).await })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_sealed_before_save_redoes_only_the_exact_pair() {
    let (runtime, _path) = construction_runtime();
    let root = runtime.path().to_owned();
    with_managed(move |scope| {
        Box::pin(async move { crash_cut(scope, &root, "sealed", false, false).await })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_sealed_receipt_rejects_a_changed_runner_owner() {
    let (runtime, _path) = construction_runtime();
    let root = runtime.path().to_owned();
    with_managed(move |scope| {
        Box::pin(async move { crash_cut(scope, &root, "sealed", true, false).await })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_sealed_receipt_survives_an_engine_probe_failure() {
    let (runtime, _path) = construction_runtime();
    let root = runtime.path().to_owned();
    with_managed(move |scope| {
        Box::pin(async move { crash_cut(scope, &root, "sealed", false, true).await })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_real_refusal_restores_but_unknown_keeps_both_guests() {
    for (provider_switch, unknown) in [(false, false), (false, true), (true, false), (true, true)] {
        let (runtime, _path) = construction_runtime();
        let root = runtime.path().to_owned();
        with_managed(move |scope| Box::pin(async move {
            let source = start_source(scope, &root, ContainerRuntimeName::Docker, !provider_switch).await;
            if !provider_switch {
                assert_vertex_inputs(&root, OLD, true);
                crate::session::config::update_config(|settings| settings.sandbox.environment.clear()).unwrap();
            }
            let state = scope.state.clone();
            let id = source.before.id.clone();
            std::fs::write(root.join("next-id"), NEW).unwrap();
            let (seen, reached) = tokio::sync::oneshot::channel();
            let mut seen = Some(seen);
            let agent = if provider_switch { "claude" } else { "codex" };
            let rpc = if provider_switch { "session/load" } else { "session/new" };
            let (config, replacement) = peer(scope, &root, Path::new(&source.before.project_path), agent, "target", move |request| {
                match request["method"].as_str().unwrap() {
                    "initialize" => Some(initialize(request)),
                    method if method == rpc => {
                        seen.take().unwrap().send(()).unwrap();
                        (!unknown).then(|| json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"original target refused establishment"}}))
                    }
                    method => panic!("refusal target unexpectedly issued {method}"),
                }
            });
            let _events = scope.bind_external_launch(&id, config);
            let switch_id = uuid::Uuid::new_v4().to_string();
            let switching = async {
                if provider_switch {
                    super::api::switch_acp_provider(State(state.clone()), SessionPath(id.clone()),
                        Ok(Json(serde_json::from_value(json!({"provider":"vertex", "switch_id":switch_id})).unwrap())))
                        .await.into_response()
                } else {
                    super::api::switch_for_test(state.clone(), id.clone(), "agent", "codex").await
                }
            };
            let mut dispatched = false;
            let mut switching = Box::pin(switching);
            let response = tokio::time::timeout(DEADLINE, async {
                tokio::select! {
                    biased;
                    sent = reached => sent.expect("target Native request witness"),
                    response = &mut switching => {
                        let status = response.status();
                        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                        panic!("switch ended before {rpc}: {status}, {} (requests: {:?})", String::from_utf8_lossy(&body), replacement.requests());
                    }
                }
                dispatched = true;
                if unknown {
                    replacement.close_stdout().await;
                }
                switching.await
            }).await.unwrap_or_else(|_| panic!(
                "on-wire disposition did not settle: provider={provider_switch}, unknown={unknown}, dispatched={dispatched}, requests={:?}",
                replacement.requests()
            ));
            assert!(!response.status().is_success());
            let row = durable_row(&id);
            assert_eq!(row.sandbox_pin, source.before.sandbox_pin);
            assert_eq!(row.sandbox_info, source.before.sandbox_info);
            assert_guests(&source, NEW);
            assert_eq!(replacement.requests(), ["initialize", rpc]);
            if unknown {
                assert_eq!(row.agent_name.as_deref(), Some(agent));
                assert_eq!(row.agent_provider.as_deref(), provider_switch.then_some("vertex"));
                assert!(matches!(row.acp_establishment, Some(AcpEstablishment::Blocked { .. })));
                assert_eq!(row.staged_sandbox_switch.as_ref().unwrap().phase, SandboxSwitchPhase::Staged);
                assert!(state.acp_supervisor.take_respawn_requests().is_empty());
                match reopen_journal().sealed_sandbox_switch_receipt(&id) {
                    Ok((receipt, _)) => assert_ne!(receipt.attempt.id, row.staged_sandbox_switch.as_ref().unwrap().attempt.id,
                        "an actual EOF does not manufacture the target's success seal"),
                    Err(error) => assert!(error.is::<crate::acp::establishment::EstablishmentRefusal>(),
                        "only an absent/unconfirmed seal is expected, not a journal read error: {error:#}"),
                }
            } else {
                assert_eq!(row.agent_name, source.before.agent_name);
                assert_eq!(row.resume_intent, source.before.resume_intent);
                assert_eq!(row.acp_session_id, source.before.acp_session_id);
                assert_eq!(row.staged_sandbox_switch.as_ref().unwrap().phase,
                    if provider_switch { SandboxSwitchPhase::Refused } else { SandboxSwitchPhase::Restored });
                assert_eq!(state.acp_supervisor.take_respawn_requests(), std::slice::from_ref(&id));
            }
            if provider_switch {
                use crate::acp::provider_switch::ProviderSwitchOutcomeState;
                let outcome = state.acp_supervisor.provider_switch_outcome(&id, &switch_id).await.unwrap().unwrap();
                assert_eq!(outcome.state, if unknown { ProviderSwitchOutcomeState::Failed } else { ProviderSwitchOutcomeState::Refused });
                assert_ne!(outcome.state, ProviderSwitchOutcomeState::Validated);
            }
            state.acp_supervisor.detach_all().await;
            let restored = reopen_state(row.clone(), reopen_journal()).await;
            super::acp_reconciler::recover_startup_sandbox_switches(&restored).await;
            restored.runtime.work.drain().await;
            let recovered = durable_row(&id);
            if unknown {
                assert_eq!(recovered.acp_establishment, row.acp_establishment);
                assert_eq!(recovered.staged_sandbox_switch, row.staged_sandbox_switch);
                assert_eq!(recovered.sandbox_pin, row.sandbox_pin);
                assert_guests(&source, NEW);
                assert!(restored.acp_supervisor.take_respawn_requests().is_empty());
            } else {
                assert_eq!(recovered.agent_name, source.before.agent_name);
                assert_eq!(recovered.agent_provider, source.before.agent_provider);
                assert_eq!(recovered.sandbox_pin, source.before.sandbox_pin);
                assert!(recovered.staged_sandbox_switch.is_none(), "exact refusal cleanup is idempotent after reopening");
                assert!(!root.join("resources").join(NEW).exists());
                assert!(root.join("resources").join(OLD).is_dir());
                assert_eq!(std::fs::read_to_string(root.join("resources").join(OLD).join("name")).unwrap(),
                    source.before.sandbox_info.as_ref().unwrap().container_name);
            }
            assert_eq!(replacement.requests(), ["initialize", rpc], "reopened refusal/unknown recovery must not issue again");
            restored.shutdown.cancel();
        })).await;
    }
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_stop_before_dispatch_keeps_rollback_custody_without_refusal() {
    let (runtime, _path) = construction_runtime();
    let root = runtime.path().to_owned();
    with_managed(move |scope| Box::pin(async move {
        let source = start_source(scope, &root, ContainerRuntimeName::Docker, true).await;
        assert_vertex_inputs(&root, OLD, true);
        // The source keeps its launch inputs; dropping the overrides forces a distinct target.
        crate::session::config::update_config(|settings| settings.sandbox.environment.clear())
            .unwrap();
        let state = scope.state.clone();
        let id = source.before.id.clone();
        std::fs::write(root.join("next-id"), NEW).unwrap();
        let (seen, initialized) = tokio::sync::oneshot::channel();
        let mut seen = Some(seen);
        let (config, replacement) = peer(scope, &root, Path::new(&source.before.project_path), "codex", "target", move |request| {
            assert_eq!(request["method"], "initialize", "Stop precedes every Native session operation");
            seen.take().unwrap().send(()).unwrap();
            None
        });
        let _events = scope.bind_external_launch(&id, config);
        let mut switching = Box::pin(super::api::switch_for_test(state.clone(), id.clone(), "agent", "codex"));
        tokio::time::timeout(DEADLINE, async {
            tokio::select! {
                result = &mut switching => {
                    let status = result.status();
                    let body = axum::body::to_bytes(result.into_body(), usize::MAX).await.unwrap();
                    panic!("switch ended before its genuine initialize hold: {status}: {}", String::from_utf8_lossy(&body));
                }
                result = initialized => result.unwrap(),
            }
        }).await.expect("actual staged target reached initialize before dispatch");
        let staged = durable_row(&id);
        assert!(matches!(staged.acp_establishment, Some(AcpEstablishment::Pending {
            dispatch: Some(EstablishmentDispatch::Unissued), ..
        })));
        assert_guests(&source, NEW);
        assert_vertex_inputs(&root, NEW, false);
        let stop = super::api::shutdown_acp(State(state.clone()), SessionPath(id.clone()), axum::extract::Query(Default::default()));
        let (response, stop) = tokio::time::timeout(DEADLINE, async {
            tokio::join!(switching, stop)
        }).await.expect("Stop cancels the real constructor, not a forged dispatch result");
        assert!(!response.status().is_success());
        let stop = stop.into_response();
        let status = stop.status();
        let body = axum::body::to_bytes(stop.into_body(), usize::MAX).await.unwrap();
        assert!(status.is_success(), "Stop {status}: {}", String::from_utf8_lossy(&body));
        let row = durable_row(&id);
        assert_eq!(row.status, crate::session::Status::Stopped);
        assert_eq!(row.sandbox_pin, source.before.sandbox_pin);
        assert_eq!(replacement.requests(), ["initialize"]);
        assert!(row.staged_sandbox_switch.as_ref().is_none_or(|stage| {
            stage.phase != SandboxSwitchPhase::Refused && stage.phase != SandboxSwitchPhase::Committed
        }));
        assert!(state.acp_supervisor.take_respawn_requests().is_empty());
        let restored = reopen_state(row, reopen_journal()).await;
        super::acp_reconciler::recover_startup_sandbox_switches(&restored).await;
        restored.runtime.work.drain().await;
        let recovered = durable_row(&id);
        assert_eq!(recovered.status, crate::session::Status::Stopped);
        assert_eq!(recovered.sandbox_pin, source.before.sandbox_pin);
        assert_eq!(recovered.agent_name, source.before.agent_name);
        assert_eq!(recovered.acp_session_id, source.before.acp_session_id);
        assert!(recovered.staged_sandbox_switch.is_none(), "exact unissued Stop settles rollback despite the new lifecycle generation");
        assert!(!root.join("resources").join(NEW).exists());
        assert!(root.join("resources").join(OLD).is_dir());
        assert_eq!(std::fs::read_to_string(root.join("resources").join(OLD).join("name")).unwrap(),
            source.before.sandbox_info.as_ref().unwrap().container_name);
        assert!(restored.acp_supervisor.take_respawn_requests().is_empty());
        restored.shutdown.cancel();
    })).await;
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_without_predecessor_saves_target_without_cleanup_debt() {
    let (runtime, _path) = construction_runtime();
    let root = runtime.path().to_owned();
    with_managed(move |scope| Box::pin(async move {
        let source = start_source(scope, &root, ContainerRuntimeName::Docker, false).await;
        let id = source.before.id.clone();
        std::fs::remove_dir_all(root.join("resources").join(OLD)).unwrap();
        std::fs::write(root.join("next-id"), NEW).unwrap();
        let (config, replacement) = peer(scope, &root, Path::new(&source.before.project_path), "codex", "target", |request| {
            Some(match request["method"].as_str().unwrap() {
                "initialize" => initialize(request),
                "session/new" => json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessionId":TARGET}}),
                method => panic!("no-predecessor target unexpectedly issued {method}"),
            })
        });
        let _events = scope.bind_external_launch(&id, config);
        let response = tokio::time::timeout(DEADLINE, super::api::switch_for_test(scope.state.clone(), id.clone(), "agent", "codex")).await.expect("a Docker switch with proved absence can create its exact rollbackable target");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(status.is_success(), "no-predecessor switch {status}: {}", String::from_utf8_lossy(&body));
        let row = durable_row(&id);
        assert_eq!(row.acp_session_id.as_deref(), Some(TARGET));
        assert_eq!(row.sandbox_pin.as_ref().unwrap().container_id, NEW);
        assert!(matches!(row.acp_establishment, Some(AcpEstablishment::Applied { .. })));
        assert!(row.staged_sandbox_switch.is_none(), "no fictitious predecessor retirement debt");
        assert!(row.unsaved_container.is_none());
        assert_eq!(replacement.requests(), ["initialize", "session/new"]);
        assert_eq!(std::fs::read_dir(root.join("resources")).unwrap().count(), 1);
        assert_eq!(std::fs::read_to_string(root.join("resources").join(NEW).join("adapter-sentinel")).unwrap(), "target");
    })).await;
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_apple_missing_guest_refuses_before_mutation_but_start_creates() {
    let (runtime, _path) = construction_runtime();
    let root = runtime.path().to_owned();
    with_managed(move |scope| {
        Box::pin(async move {
            let source =
                start_source(scope, &root, ContainerRuntimeName::AppleContainer, false).await;
            let id = source.before.id.clone();
            let old = source
                .before
                .sandbox_pin
                .as_ref()
                .unwrap()
                .container_id
                .clone();
            std::fs::remove_dir_all(root.as_path().join("resources").join(&old)).unwrap();
            std::fs::write(root.as_path().join("calls"), "").unwrap();
            let owner = scope.state.acp_supervisor.current_lease(&id);
            let response =
                super::api::switch_for_test(scope.state.clone(), id.clone(), "provider", "vertex")
                    .await;
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(
                !status.is_success(),
                "an Apple switch cannot create an unrollbackable target: {status}: {body}"
            );
            assert!(
                body.contains("sandbox is missing"),
                "expected an Apple missing-sandbox refusal, got {status}: {body}"
            );
            let row = durable_row(&id);
            assert_eq!(row.acp_establishment, source.before.acp_establishment);
            assert_eq!(row.sandbox_pin, source.before.sandbox_pin);
            assert_eq!(row.agent_provider, source.before.agent_provider);
            assert!(row.staged_sandbox_switch.is_none());
            assert_eq!(
                scope.state.acp_supervisor.current_lease(&id),
                owner,
                "refusal precedes worker retirement"
            );
            assert_eq!(source.native.requests(), ["initialize", "session/load"]);
            let calls = std::fs::read_to_string(root.as_path().join("calls")).unwrap();
            assert!(
                !calls.lines().any(|call| matches!(
                    call.split_whitespace().next(),
                    Some("run" | "start" | "stop" | "rename" | "delete" | "rm")
                )),
                "{calls}"
            );
            assert_eq!(
                std::fs::read_dir(root.as_path().join("resources"))
                    .unwrap()
                    .count(),
                0
            );
            // Ordinary Start still owns creation of a missing Apple sandbox. Retire
            // the actual source first; do not turn a switch's stage into a Start.
            source.client.retire_connection().await.unwrap();
            let (config, started) = peer(
                scope,
                root.as_path(),
                Path::new(&row.project_path),
                "claude",
                "ordinary-start",
                |request| {
                    Some(match request["method"].as_str().unwrap() {
                        "initialize" => initialize(request),
                        "session/load" => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                        method => panic!("ordinary Apple Start unexpectedly issued {method}"),
                    })
                },
            );
            let events = scope.bind_external_launch(&id, config);
            let response = super::api::spawn_acp(
                State(scope.state.clone()),
                SessionPath(id.clone()),
                Ok(Json(serde_json::from_value(json!({})).unwrap())),
            )
            .await
            .into_response();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(
                status.is_success(),
                "ordinary Apple Start must not inherit switch-only refusal: {status}: {}",
                String::from_utf8_lossy(&body)
            );
            scope
                .observe_external_resume(id.clone(), events)
                .await
                .ready()
                .await;
            let restarted = durable_row(&id);
            assert!(restarted.staged_sandbox_switch.is_none());
            assert_eq!(restarted.sandbox_pin.as_ref().unwrap().container_id, old);
            assert_eq!(started.requests(), ["initialize", "session/load"]);
            assert_eq!(
                std::fs::read_to_string(
                    root.as_path()
                        .join("resources")
                        .join(old)
                        .join("adapter-sentinel")
                )
                .unwrap(),
                "ordinary-start"
            );
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(hook_base)]
async fn atomic_switch_apple_proved_reuse_keeps_the_same_guest() {
    let (runtime, _path) = construction_runtime();
    let root = runtime.path().to_owned();
    with_managed(move |scope| {
        Box::pin(async move {
            let source =
                start_source(scope, &root, ContainerRuntimeName::AppleContainer, true).await;
            assert_eq!(source.before.agent_provider, None);
            let guest = source.before.sandbox_pin.as_ref().unwrap();
            let resource = root.join("resources").join(&guest.container_id);
            let env = std::fs::read_to_string(resource.join("env")).unwrap();
            for (key, value) in [
                ("CLAUDE_CODE_USE_VERTEX", "1"),
                ("CLAUDE_CODE_USE_BEDROCK", ""),
            ] {
                let held = env.lines().rev().find_map(|line| {
                    let (name, value) = line.split_once('=')?;
                    (name == key).then_some(value)
                });
                assert_eq!(held, Some(value), "effective guest input {key}");
            }
            let id = source.before.id.clone();
            let (config, replacement) = peer(
                scope,
                root.as_path(),
                Path::new(&source.before.project_path),
                "claude",
                "reused",
                |request| {
                    Some(match request["method"].as_str().unwrap() {
                        "initialize" => initialize(request),
                        "session/load" => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                        method => panic!("Apple reuse unexpectedly issued {method}"),
                    })
                },
            );
            let _events = scope.bind_external_launch(&id, config);
            std::fs::write(root.as_path().join("calls"), "").unwrap();
            let response = tokio::time::timeout(
                DEADLINE,
                super::api::switch_for_test(scope.state.clone(), id.clone(), "provider", "vertex"),
            )
            .await
            .expect("proved Apple reuse reaches its real Load");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(
                status.is_success(),
                "Apple reuse {status}: {}",
                String::from_utf8_lossy(&body)
            );
            let row = durable_row(&id);
            assert_eq!(row.agent_provider.as_deref(), Some("vertex"));
            assert_eq!(row.sandbox_pin, source.before.sandbox_pin);
            assert_eq!(row.acp_session_id, source.before.acp_session_id);
            assert!(matches!(
                row.acp_establishment,
                Some(AcpEstablishment::Applied { .. })
            ));
            assert_eq!(replacement.requests(), ["initialize", "session/load"]);
            assert_eq!(
                std::fs::read_dir(root.as_path().join("resources"))
                    .unwrap()
                    .count(),
                1
            );
            let calls = std::fs::read_to_string(root.as_path().join("calls")).unwrap();
            assert!(
                !calls.lines().any(|call| matches!(
                    call.split_whitespace().next(),
                    Some("run" | "stop" | "rename" | "delete" | "rm")
                )),
                "reuse may not replace or retire its guest: {calls}"
            );
        })
    })
    .await;
}
