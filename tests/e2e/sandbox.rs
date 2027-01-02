use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serial_test::parallel;

use crate::harness::{agent_session_id_of, require_tmux, wait_until, TuiTestHarness};

fn docker_test_image() -> Option<String> {
    cached_test_image(Command::new("docker"))
}

/// `docker` must reach the same endpoint as the test that uses the image.
fn cached_test_image(mut docker: Command) -> Option<String> {
    let image = std::env::var("AOE_SANDBOX_TEST_IMAGE")
        .unwrap_or_else(|_| "ghcr.io/agent-of-empires/aoe-sandbox:latest".into());
    let available = agent_of_empires::process::run_with_timeout(
        docker
            .args(["image", "inspect", &image])
            .stdin(Stdio::null()),
        Duration::from_secs(30),
    )
    .ok()
    .flatten()
    .is_some_and(|output| output.status.success());
    assert!(
        available || std::env::var("AOE_REQUIRE_DOCKER_TESTS").as_deref() != Ok("1"),
        "Docker or the sandbox image {image} is unavailable (AOE_REQUIRE_DOCKER_TESTS=1)"
    );
    if !available {
        eprintln!("Skipping Docker test: Docker or cached image {image} is unavailable");
    }
    available.then_some(image)
}

/// Exercises `aoe add --sandbox` which builds the full container config.
/// This would have caught the duplicate mount points bug (commit 92d2e53).
///
/// Requires a running Docker daemon; marked `#[ignore]` for CI.
#[test]
#[parallel]
#[ignore = "requires Docker daemon"]
fn test_cli_add_with_sandbox() {
    require_tmux!();
    let image = docker_test_image().expect("ignored Docker test requires a cached sandbox image");
    let mut h = TuiTestHarness::new_in_tmp("cli_sandbox");
    h.use_codex_agent();
    h.append_config("[sandbox]\ncontainer_runtime = \"docker\"");
    h.stop_daemon_on_drop();
    let mut cleanup = SandboxCleanup::default();
    let project = h.project_path();

    let output = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "Sandbox E2E",
        "--sandbox-image",
        &image,
    ]);
    assert!(
        output.status.success(),
        "aoe add --sandbox failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    cleanup
        .ids
        .push(crate::harness::parse_session_id(&String::from_utf8_lossy(
            &output.stdout,
        )));
    let list_output = h.run_cli(&["list", "--json"]);
    assert!(list_output.status.success());

    let stdout = String::from_utf8_lossy(&list_output.stdout);
    assert!(
        stdout.contains("Sandbox E2E"),
        "list should contain the sandboxed session.\nOutput:\n{}",
        stdout
    );
}

/// Regression test for #1989: on_create hooks must execute inside the sandbox
/// container, not on the host, when `aoe add --sandbox` is used.
///
/// Before the fix, the CLI called `execute_hooks()` unconditionally with
/// `HookTarget::Local`, ignoring `sandbox_info`. The TUI already handled this
/// correctly via `execute_hooks_in_container_streamed`.
///
/// Requires a running Docker daemon; marked `#[ignore]` for CI.
#[test]
#[parallel]
#[ignore = "requires Docker daemon"]
fn test_cli_add_sandbox_on_create_hooks_run_in_container() {
    require_tmux!();
    let image = docker_test_image().expect("ignored Docker test requires a cached sandbox image");
    let mut h = TuiTestHarness::new_in_tmp("cli_sandbox_hooks");
    h.use_codex_agent();
    h.append_config("[sandbox]\ncontainer_runtime = \"docker\"");
    h.stop_daemon_on_drop();
    let mut cleanup = SandboxCleanup::default();
    let project = h.project_path();

    // A path in /tmp that both host and container own as separate namespaces.
    // If the hook runs on the HOST (the bug), this file appears on the host.
    // If it runs correctly INSIDE the container, it only exists in the
    // container's ephemeral /tmp and is invisible on the host.
    let marker = format!("/tmp/aoe-sandbox-hook-{}", std::process::id());
    // Guard against a stale marker from a prior crashed run.
    match std::fs::remove_file(&marker) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("remove stale sandbox hook marker: {error}"),
    }

    let aoe_config_dir = project.join(".agent-of-empires");
    std::fs::create_dir_all(&aoe_config_dir).expect("create config dir");
    std::fs::write(
        aoe_config_dir.join("config.toml"),
        format!("[hooks]\non_create = [\"touch {}\"]\n", marker),
    )
    .expect("write repo config");

    let output = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "--sandbox-image",
        &image,
        "--trust-hooks",
        "-t",
        "SandboxHookTest",
    ]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "aoe add --sandbox --trust-hooks failed:\nstdout: {}\nstderr: {}",
        stdout,
        stderr
    );
    let id = crate::harness::parse_session_id(&stdout);
    cleanup.ids.push(id.clone());
    let ran_inside = Command::new("docker")
        .args([
            "exec",
            &format!("aoe-sandbox-{}", &id[..8]),
            "test",
            "-f",
            &marker,
        ])
        .status()
        .expect("docker exec");
    assert!(
        ran_inside.success(),
        "on_create hook did not run in the container"
    );
    // Regression guard: the marker must NOT exist on the host. Before the fix,
    // the CLI ran hooks via HookTarget::Local so the file would have appeared
    // here. The correct path runs the hook inside the container, where the
    // host's /tmp is not visible.
    assert!(
        !std::path::Path::new(&marker).exists(),
        "on_create hook ran on the host instead of inside the container \
         (regression of #1989): marker found at {}",
        marker
    );
}

#[cfg(unix)]
#[test]
#[parallel]
fn migrate_reports_a_running_sandbox_until_it_stops() {
    // Relative to the binary under test, which may be older than this harness.
    let schemas: [fn(u32) -> u32; 3] = [|current| current - 1, |current| current, |_| 32];
    for schema in schemas {
        migrate_running_sandbox_from_schema(schema);
    }
}

#[cfg(unix)]
fn migrate_running_sandbox_from_schema(schema: fn(u32) -> u32) {
    use agent_of_empires::{containers::DockerContainer, session::Instance};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let mut h = TuiTestHarness::new_in_tmp("migrate_running_sandbox");
    fs::set_permissions(h.home_path(), fs::Permissions::from_mode(0o700)).unwrap();
    h.append_config("[sandbox]\ncontainer_runtime = \"docker\"");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    let running = h.home_path().join("running-container");
    h.set_env("AOE_TEST_RUNNING_CONTAINER", running.as_os_str());
    let bin = h.install_path_command("docker");
    fs::write(
        bin.join("docker"),
        r#"#!/bin/sh
case "$1" in
  --version|info) exit 0 ;;
  volume)
    [ "$2" = inspect ] || exit 1
    printf 'Error: No such volume: %s\n' "$3" >&2
    exit 1 ;;
  ps)
    if [ -f "$AOE_TEST_RUNNING_CONTAINER" ]; then
      printf '%s\trunning\n' "$(cat "$AOE_TEST_RUNNING_CONTAINER")"
    fi
    exit 0 ;;
  inspect|"container")
    echo 'Error: No such container: fixture' >&2
    exit 1 ;;
esac
exit 1
"#,
    )
    .unwrap();
    h.run_cli_ok(&["migrate"]);
    let version = crate::harness::app_dir_in(h.home_path()).join(".schema_version");
    let schema = schema(
        fs::read_to_string(&version)
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    );
    fs::write(&version, schema.to_string()).unwrap();

    let mut instance = Instance::new("Legacy sandbox", h.project_path().to_str().unwrap());
    instance.tool = "codex".into();
    let name = DockerContainer::generate_name(&instance.id);
    let mut row = serde_json::to_value(&instance).unwrap();
    row["sandbox_store_generation"] = serde_json::json!(2);
    row["sandbox_info"] = serde_json::json!({
        "enabled": true, "image": "fixture", "container_name": name
    });
    fs::write(h.sessions_path(), serde_json::to_vec(&[row]).unwrap()).unwrap();
    let original = h
        .home_path()
        .join(".codex/sandbox-v2")
        .join(&instance.id)
        .join("sessions/original.jsonl");
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    fs::write(&original, b"original").unwrap();
    fs::write(&running, name).unwrap();

    let output = h.run_cli(&["migrate"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("stop its container").count(),
        1,
        "schema {schema}: {stderr}"
    );
    assert!(!output.status.success(), "schema {schema}: {stderr}");
    assert!(stderr.contains(&instance.id), "{stderr}");
    assert!(stderr.contains("isolation remains pending"), "{stderr}");
    assert!(!stderr.contains("migrations complete"), "{stderr}");
    assert!(h.read_sessions()[0].get("sandbox_content_policy").is_none());
    assert_eq!(fs::read(&original).unwrap(), b"original");

    fs::remove_file(running).unwrap();
    let output = h.run_cli(&["migrate"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("migrations complete"), "{stderr}");
    assert_eq!(h.read_sessions()[0]["sandbox_content_policy"], 1);
}

const CAPTURE_DEADLINE: Duration = Duration::from_secs(60);

/// Stands in for Codex inside the container. It publishes a rollout under the
/// per-session store mounted at `$CODEX_HOME`, which is what the poller reads,
/// and records the id it chose, via rename so the host never reads a partial value.
const CODEX_SHIM_DOCKERFILE: &str = r#"RUN printf '%s\n' '#!/bin/sh' \
  'id=$(cat /proc/sys/kernel/random/uuid)' \
  'dir="${CODEX_HOME:?}/sessions/2026/01/01"' \
  'mkdir -p "$dir"' \
  'printf "{\"type\":\"session_meta\",\"payload\":{\"id\":\"%s\",\"cwd\":\"%s\"}}\n" "$id" "$PWD" > "$dir/rollout-2026-01-01T00-00-00-$id.jsonl"' \
  'printf "%s" "$id" > "$CODEX_HOME/published-id.tmp"' \
  'mv "$CODEX_HOME/published-id.tmp" "$CODEX_HOME/published-id"' \
  'exec sleep 600' > /usr/local/bin/codex \
 && chmod +x /usr/local/bin/codex
"#;

/// Removes the sessions' containers and this invocation's image on every exit
/// path. Create it before building so a failed build is also torn down.
#[derive(Default)]
struct SandboxCleanup {
    image: Option<String>,
    ids: Vec<String>,
}

impl SandboxCleanup {
    /// A tag no concurrent invocation or pre-existing image shares.
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        Self {
            image: Some(format!("aoe-e2e-codex-shim-{}-{nanos}", std::process::id())),
            ids: Vec::new(),
        }
    }
}

impl Drop for SandboxCleanup {
    fn drop(&mut self) {
        for id in &self.ids {
            _ = Command::new("docker")
                .args(["rm", "-f", &format!("aoe-sandbox-{}", &id[..8])])
                .output();
        }
        if let Some(image) = &self.image {
            _ = Command::new("docker").args(["rmi", "-f", image]).output();
        }
    }
}

fn build_codex_shim_image(image: &str, base: &str) {
    let mut build = Command::new("docker")
        .args(["build", "-q", "-t", image, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn docker build");
    build
        .stdin
        .take()
        .expect("docker build stdin")
        .write_all(format!("FROM {base}\n{CODEX_SHIM_DOCKERFILE}").as_bytes())
        .expect("write Dockerfile");
    let out = build.wait_with_output().expect("docker build");
    assert!(
        out.status.success(),
        "docker build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Two sandboxed Codex sessions in one profile each capture the id their own
/// container published (#4157). A log-only check would miss the original bug:
/// the ambiguous-store deferral is a warn and the session still starts.
///
/// Requires a running Docker daemon; marked `#[ignore]` for CI.
#[test]
#[parallel]
#[ignore = "requires Docker daemon"]
fn two_sandboxed_codex_sessions_capture_their_own_ids() {
    require_tmux!();

    let base = docker_test_image().expect("ignored Docker test requires a cached sandbox image");
    let mut h = TuiTestHarness::new_in_tmp("sandbox_codex_capture");
    h.use_codex_agent();
    h.append_config("[sandbox]\ncontainer_runtime = \"docker\"");
    h.stop_daemon_on_drop();
    let mut cleanup = SandboxCleanup::new();
    build_codex_shim_image(cleanup.image.as_deref().unwrap(), &base);

    let mut ids = Vec::new();
    for name in ["codex-A", "codex-B"] {
        let project = h.home_path().join(name);
        std::fs::create_dir_all(&project).expect("mkdir project");
        let id = h.add_session(&[
            project.to_str().unwrap(),
            "-t",
            name,
            "-c",
            "codex",
            "--sandbox",
            "--sandbox-image",
            cleanup.image.as_deref().unwrap(),
        ]);
        cleanup.ids.push(id.clone());
        ids.push(id);
    }
    for id in &ids {
        h.run_cli_ok(&["session", "start", id]);
    }

    let published = |id: &str| {
        h.home_path()
            .join(".codex/sandbox-v2")
            .join(id)
            .join("published-id")
    };
    let deadline = Instant::now() + CAPTURE_DEADLINE;
    let expected: Vec<String> = ids
        .iter()
        .map(|id| loop {
            if let Ok(published_id) = std::fs::read_to_string(published(id)) {
                break published_id;
            }
            assert!(
                Instant::now() < deadline,
                "the shim in {id} never published an id"
            );
            std::thread::sleep(Duration::from_millis(100));
        })
        .collect();
    assert_ne!(
        expected[0], expected[1],
        "the shims must publish distinct ids"
    );

    // A bare CLI launch exits with its poller, so the TUI hosts it.
    h.spawn_tui();
    h.wait_for_ready();

    loop {
        let sessions = h.try_read_sessions();
        let captured: Vec<Option<String>> = ids
            .iter()
            .map(|id| agent_session_id_of(&sessions, id))
            .collect();
        if captured.iter().all(Option::is_some) {
            for ((id, want), got) in ids.iter().zip(&expected).zip(&captured) {
                assert_eq!(got.as_deref(), Some(want.as_str()), "session {id}");
            }
            return;
        }
        assert!(
            Instant::now() < deadline,
            "sessions never captured their ids: {captured:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[tokio::test]
#[parallel]
async fn native_purge_never_starts_the_managed_container() {
    use agent_of_empires::session::Instance;
    use std::{fs, path::PathBuf, process::Command, time::Duration};
    crate::harness::require_tmux!();
    const HOST: &str = "unix:///var/run/docker.sock";
    fn local_docker() -> Command {
        let mut command = Command::new("docker");
        command
            .env("DOCKER_HOST", HOST)
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_TLS")
            .env_remove("DOCKER_TLS_VERIFY");
        command
    }
    fn docker(args: &[&str]) -> std::io::Result<Option<std::process::Output>> {
        // Sibling tests build images on the same daemon, which slows `create`.
        agent_of_empires::process::run_with_timeout(
            local_docker().args(args),
            Duration::from_secs(120),
        )
    }
    let Some(image) = cached_test_image(local_docker()) else {
        return;
    };
    let mut h = TuiTestHarness::new_in_tmp("native_purge_entrypoint");
    h.install_path_command("codex");
    for (key, value) in [
        ("DOCKER_HOST", HOST),
        ("DOCKER_CONTEXT", ""),
        ("DOCKER_TLS", ""),
        ("DOCKER_TLS_VERIFY", ""),
        ("AGENT_OF_EMPIRES_PROFILE", "default"),
    ] {
        h.set_env(key, value);
    }
    h.stop_daemon_on_drop();
    let app = crate::harness::app_dir_in(h.home_path());
    let config_path = app.join("config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[sandbox]\ncontainer_runtime = \"docker\"\n");
    fs::write(config_path, config).unwrap();
    let project = h.project_path();
    {
        let repository = git2::Repository::init(&project).unwrap();
        let signature = git2::Signature::now("Test", "test@example.invalid").unwrap();
        let tree_id = repository.index().unwrap().write_tree().unwrap();
        let tree = repository.find_tree(tree_id).unwrap();
        repository
            .commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
            .unwrap();
    }
    let added = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "--worktree",
        "purge-entrypoint",
        "--new-branch",
        "--tool",
        "codex",
        "--sandbox-image",
        &image,
    ]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    h.run_cli_ok(&["serve", "--stop"]);
    let rows_path = app.join("profiles/default/sessions.json");
    let mut rows: Vec<Instance> = serde_json::from_slice(&fs::read(&rows_path).unwrap()).unwrap();
    let row = &mut rows[0];
    assert!(row.worktree_info.as_ref().unwrap().managed_by_aoe);
    let worktree = PathBuf::from(&row.project_path);
    let control = h.home_path().join("container-control");
    fs::create_dir(&control).unwrap();
    fs::write(worktree.join("owned-data"), "keep until runtime teardown").unwrap();
    struct OwnedContainer {
        name: String,
        worktree: PathBuf,
        control: PathBuf,
    }
    impl Drop for OwnedContainer {
        fn drop(&mut self) {
            let Some(output) = docker(&["container", "inspect", &self.name])
                .ok()
                .flatten()
                .filter(|output| output.status.success())
            else {
                return;
            };
            let Ok(values) = serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
            else {
                return;
            };
            let Some(value) = values.first() else {
                return;
            };
            let Some(mounts) = value["Mounts"].as_array() else {
                return;
            };
            if [&self.worktree, &self.control].iter().all(|path| {
                mounts
                    .iter()
                    .any(|mount| mount["Source"].as_str() == path.to_str())
            }) {
                if let Some(id) = value["Id"].as_str() {
                    _ = docker(&["rm", "-fv", id]);
                }
            }
        }
    }
    let sandbox = row.sandbox_info.as_mut().unwrap();
    let owned = OwnedContainer {
        name: sandbox.container_name.clone(),
        worktree: worktree.clone(),
        control: control.clone(),
    };
    let work_mount = format!("type=bind,source={},target=/work", worktree.display());
    let control_mount = format!("type=bind,source={},target=/control", control.display());
    let created = docker(&[
        "create",
        "--pull=never",
        "--name",
        &owned.name,
        "--entrypoint",
        "/bin/sh",
        "--mount",
        &work_mount,
        "--mount",
        &control_mount,
        "--workdir",
        "/work",
        &image,
        "-c",
        "printf 'started\\n' >> /control/starts; exec sleep infinity",
    ])
    .unwrap()
    .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = String::from_utf8(created.stdout).unwrap().trim().to_owned();
    sandbox.container_id = Some(id.clone());
    sandbox.container_workdir = Some("/work".into());
    let session_id = row.id.clone();
    fs::write(&rows_path, serde_json::to_vec(&rows).unwrap()).unwrap();
    let started = h.run_cli(&["serve", "--core-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let sdk = agent_of_empires::daemon::local_unix_client(app.join("daemon/api.sock")).unwrap();
    let epoch = sdk.runtime_info().await.unwrap().epoch;
    let http = reqwest::Client::builder()
        .unix_socket(app.join("daemon/api.sock"))
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let response = http
        .delete(format!("http://localhost/api/sessions/{session_id}"))
        .header(agent_of_empires::daemon::RUNTIME_EPOCH_HEADER, epoch)
        .json(
            &serde_json::json!({"delete_worktree":true,"delete_branch":true,
                                 "delete_sandbox":true,"force_delete":true}),
        )
        .send()
        .await
        .unwrap();
    let status = response.status();
    let outcome: serde_json::Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::OK, "{outcome}");
    assert_eq!(
        outcome["cleanup_errors"],
        serde_json::json!([]),
        "{outcome}"
    );
    assert!(
        !control.join("starts").exists(),
        "purge executed the managed container entrypoint"
    );
    assert!(!worktree.exists(), "purge left the managed worktree behind");
    let filter = format!("id={id}");
    let remaining = docker(&[
        "container",
        "ls",
        "--all",
        "--quiet",
        "--no-trunc",
        "--filter",
        &filter,
    ])
    .unwrap()
    .unwrap();
    assert!(
        remaining.status.success(),
        "{}",
        String::from_utf8_lossy(&remaining.stderr)
    );
    assert!(
        remaining.stdout.is_empty(),
        "purge retained its managed container"
    );
}

#[test]
#[parallel]
#[ignore = "requires Docker daemon"]
fn structured_container_callbacks_survive_stop_restart_and_resume() {
    require_tmux!();
    let base = docker_test_image().expect("ignored Docker test requires a cached sandbox image");
    let mut h = TuiTestHarness::new_in_tmp("sandbox_acp_callbacks");
    h.install_path_command("sandbox-probe");
    h.append_config(
        "[session]\ncustom_agents = { sandbox-probe = \"sandbox-probe\" }\n\
         agent_acp_cmd = { sandbox-probe = \"sandbox-probe\" }\n\
         [sandbox]\ncontainer_runtime = \"docker\"",
    );
    h.stop_daemon_on_drop();
    let mut cleanup = SandboxCleanup::new();
    let image = cleanup.image.as_deref().unwrap();
    let context = tempfile::tempdir().unwrap();
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sandbox-acp.py"),
        context.path().join("sandbox-probe"),
    )
    .unwrap();
    std::fs::write(
        context.path().join("Dockerfile"),
        format!("FROM {base}\nCOPY sandbox-probe /usr/local/bin/sandbox-probe\nRUN chmod +x /usr/local/bin/sandbox-probe\n"),
    )
    .unwrap();
    let built = Command::new("docker")
        .args(["build", "-q", "-t", image])
        .arg(context.path())
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let project = h.project_path();
    crate::harness::init_git_repo(&project);
    h.start_daemon();
    let id = h.add_session(&[
        project.to_str().unwrap(),
        "-t",
        "Docker ACP",
        "-c",
        "sandbox-probe",
        "--structured-view",
        "--sandbox-image",
        image,
    ]);
    cleanup.ids.push(id.clone());
    let container = format!("aoe-sandbox-{}", &id[..8]);
    let inspect = || {
        let output = Command::new("docker")
            .args([
                "inspect",
                "--format",
                "{{.Id}} {{.State.Running}}",
                &container,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    for (prompt, loaded) in [("before-stop", false), ("after-restart", true)] {
        h.prompt_until_accepted(&id, prompt, Duration::from_secs(60));
        let expected = format!(
            "fs={prompt};terminal={prompt};exit=0;loaded={}",
            if loaded { "True" } else { "False" }
        );
        wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
            let history = h.run_cli(&["acp", "history", &id, "--json"]);
            let body = String::from_utf8_lossy(&history.stdout);
            if body.contains(&expected) {
                Ok(())
            } else {
                Err(body.into_owned())
            }
        });
        assert_eq!(
            std::fs::read_to_string(project.join("sandbox-probe.txt")).unwrap(),
            prompt
        );
        assert!(inspect().ends_with(" true"));
        if !loaded {
            let before = inspect();
            h.run_cli_ok(&["acp", "stop", &id]);
            let stopped = Command::new("docker")
                .args(["stop", &container])
                .output()
                .unwrap();
            assert!(
                stopped.status.success(),
                "{}",
                String::from_utf8_lossy(&stopped.stderr)
            );
            assert_eq!(inspect(), before.replace(" true", " false"));
            h.run_cli_ok(&["acp", "restart", &id]);
            wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
                let after = inspect();
                if after == before {
                    Ok(())
                } else {
                    Err(after)
                }
            });
        }
    }
    h.run_cli_ok(&["acp", "stop", &id]);
}
