//! Helpers shared by the tests of more than one `instance` submodule.

use super::*;

/// Re-enter one libtest entry to execute the real frozen-environment helper.
#[cfg(unix)]
pub fn frozen_test_helper(root: &std::path::Path, entry: &str) -> impl Drop {
    use std::os::unix::fs::PermissionsExt;
    let helper = root.join("native-helper");
    let entry = entry.split_once("::").expect("full Rust test path").1;
    std::fs::write(&helper, format!("#!/bin/sh\nAOE_FROZEN_NATIVE_TEST_CHILD=1 exec {} --exact {} --nocapture --test-threads=1\n", crate::session::environment::shell_escape(std::env::current_exe().unwrap().to_str().unwrap()), crate::session::environment::shell_escape(entry))).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    crate::process::test_support::NativeLaunchExecutable::install(helper)
}

/// Makes `Session::existence()` resolve to `Absent` whatever tmux server is up
/// (#2936). Keep the guard bound and mark the test serial: the cache is global.
#[cfg(test)]
#[must_use]
pub(super) fn force_session_absent() -> crate::tmux::SessionCacheGuard {
    let guard = crate::tmux::SessionCacheGuard::capture();
    guard.force_present(&["aoe_some_other_session"]);
    guard
}

/// Seeds the global `agent_detect_as` registry for one profile; the guard
/// restores the prior entries on drop.
pub fn install_aliases(
    profile: &str,
    aliases: &[(&str, &str)],
) -> crate::tmux::status_rules::ProfileRegistryGuard {
    let guard = crate::tmux::status_rules::ProfileRegistryGuard::take(profile);
    let mut config = crate::session::Config::default();
    for (agent, target) in aliases {
        config
            .session
            .agent_detect_as
            .insert(agent.to_string(), target.to_string());
    }
    crate::tmux::status_rules::install_from_config(profile, &config);
    guard
}

#[cfg(test)]
pub(crate) fn declare_execution_aliases(
    profile: &str,
    aliases: &[(&str, &str)],
    home: &std::path::Path,
) {
    let mut execution = toml::Table::new();
    let mut stores = toml::Table::new();
    for (alias, agent) in aliases {
        execution.insert((*alias).into(), toml::Value::String((*agent).into()));
        stores.insert(
            (*alias).into(),
            toml::Value::String(home.join(format!(".{agent}")).to_str().unwrap().into()),
        );
    }
    let session = toml::Table::from_iter([
        ("agent_execution_as".into(), toml::Value::Table(execution)),
        ("agent_config_dir".into(), toml::Value::Table(stores)),
    ]);
    let config = toml::Table::from_iter([("session".into(), toml::Value::Table(session))]);
    let path = crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, toml::to_string(&config).unwrap()).unwrap();
}

/// A path's identity for assertions: a symlinked temp or home root spells the
/// same directory two ways, so expectations compare the resolved identity.
#[cfg(test)]
pub fn path_identity(path: &std::path::Path) -> std::path::PathBuf {
    crate::session::capture::canonicalize_allowing_missing_leaf(path)
        .unwrap_or_else(|| path.to_path_buf())
}

#[cfg(test)]
pub(super) fn create_hermes_database(root: &std::path::Path) -> rusqlite::Connection {
    std::fs::create_dir_all(root).unwrap();
    let database = rusqlite::Connection::open(root.join("state.db")).unwrap();
    database.execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY, parent_session_id TEXT, end_reason TEXT, ended_at REAL, model_config TEXT, source TEXT, started_at REAL, last_activity_at REAL, session_key TEXT, cwd TEXT); CREATE TABLE messages(session_id TEXT, timestamp REAL);").unwrap();
    database
}

pub fn publish_host_pi_transcript(instance_id: &str, sid: &str, root: &std::path::Path) -> PathBuf {
    let transcript = root
        .canonicalize()
        .unwrap()
        .join(format!("time_{sid}.jsonl"));
    std::fs::write(
        &transcript,
        format!("{{\"type\":\"session\",\"id\":\"{sid}\"}}\n"),
    )
    .unwrap();
    crate::hooks::write_session_id_via_guard(instance_id, sid, None).unwrap();
    let directory = crate::hooks::ensure_instance_dir_path(instance_id).unwrap();
    std::fs::write(directory.join("session_path"), transcript.to_str().unwrap()).unwrap();
    transcript
}

#[cfg(unix)]
pub(super) fn install_container_transport(
    root: &std::path::Path,
    name: &str,
    volumes: &[crate::containers::VolumeMount],
) -> crate::session::test_support::EnvGuard {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("transport");
    let native_bin = root.join("native-bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&native_bin).unwrap();
    let program = native_bin.join("prime-agent");
    std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut mounts = volumes
        .iter()
        .map(|mount| {
            serde_json::json!({
                "Type": "bind", "Source": mount.host_path,
                "Destination": mount.container_path, "RW": !mount.read_only,
            })
        })
        .collect::<Vec<_>>();
    mounts.push(serde_json::json!({"Type": "bind", "Source": native_bin,
        "Destination": "/usr/local/bin", "RW": true}));
    let fixture = serde_json::json!({"name": name, "mounts": mounts});
    let script = r#"
const fs = require("node:fs"), path = require("node:path").posix;
const mounts = fixture.mounts.toSorted((a, b) => b.Destination.length - a.Destination.length);
function physical(p) {
  const m = mounts.find(m => p === m.Destination || p.startsWith(m.Destination + "/"));
  if (m) return m.Source + p.slice(m.Destination.length);
  return /^\/(usr|bin|lib|lib64)(\/|$)/.test(p) ? p : null;
}
function canonical(p, depth = 0) {
  if (depth > 40) throw Error("symlink loop");
  const parts = path.normalize(p).split("/").filter(Boolean);
  for (let i = 0; i < parts.length; i++) {
    const prefix = "/" + parts.slice(0, i + 1).join("/"), host = physical(prefix);
    if (host && fs.lstatSync(host, {throwIfNoEntry: false})?.isSymbolicLink()) {
      const target = fs.readlinkSync(host);
      return canonical(path.resolve(path.dirname(prefix), target, ...parts.slice(i + 1)), depth + 1);
    }
  }
  return "/" + parts.join("/");
}
let args = process.argv.slice(2);
if (args[0] === "container" && args[1] === "inspect" && args.at(-1) === fixture.name) {
  process.stdout.write(JSON.stringify({id: "fixture:" + fixture.name, mounts: fixture.mounts}) + "\n");
} else if (args[0] === "inspect" || (args[0] === "container" && args[1] === "inspect")) {
  process.exit(1);
} else if (args.shift() === "exec") {
  let cwd = "/";
  while (args[0]?.startsWith("-")) {
    if (args[0] === "-w") { args.shift(); cwd = args.shift(); }
    else throw Error("unexpected exec option: " + args[0]);
  }
  if (args.shift() !== "fixture:" + fixture.name) throw Error("unknown container generation");
  if (args.join(" ") === "env -0") {
    process.stdout.write("HOME=/root\0PATH=/usr/local/bin:/usr/bin:/bin\0");
  } else if (args[0] === "/bin/sh" && args[1] === "-c" && args[3] === "aoe-path") {
    if (args[2].includes("exit 3")) {
      const host = physical(canonical(args[4]));
      process.exit(host && fs.existsSync(host) ? 0 : 3);
    }
    process.stdout.write(canonical(args[4]) + "\n");
  } else if (args[0] === "/bin/sh" && args[1] === "-c" && args[3] === "aoe-native-program") {
    const command = args[5];
    const candidates = command.includes("/") ? [path.resolve(cwd, command)]
      : args[4].split(":").map(dir => path.resolve(cwd, dir, command));
    const found = candidates.find(p => {
      const host = physical(canonical(p));
      try { return host && fs.statSync(host).isFile() && (fs.statSync(host).mode & 0o111); }
      catch { return false; }
    });
    if (!found) process.exit(1);
    process.stdout.write(found + "\n");
  } else throw Error("unexpected native probe: " + JSON.stringify(args));
} else throw Error("unexpected transport operation: " + JSON.stringify(args));
"#;
    let runtime = bin.join("docker");
    let node = which::which("node").unwrap();
    std::fs::write(
        &runtime,
        format!("#!{}\nconst fixture = {fixture};\n{script}", node.display()),
    )
    .unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config_path = crate::session::get_app_dir().unwrap().join("config.toml");
    let mut config = std::fs::read_to_string(&config_path)
        .unwrap_or_default()
        .parse::<toml::Table>()
        .unwrap();
    config
        .entry("sandbox".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .unwrap()
        .insert(
            "container_runtime".into(),
            toml::Value::String("docker".into()),
        );
    std::fs::write(config_path, toml::to_string(&config).unwrap()).unwrap();
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    crate::session::test_support::EnvGuard::set(&[
        (
            "PATH",
            std::path::PathBuf::from(std::env::join_paths(paths).unwrap()),
        ),
        (
            "DOCKER_HOST",
            std::path::PathBuf::from(format!("unix://{}/docker.sock", root.display())),
        ),
        ("DOCKER_CONTEXT", std::path::PathBuf::new()),
        ("XDG_RUNTIME_DIR", root.to_path_buf()),
    ])
}

/// A sandboxed `tool` row on an Apple Container runtime that answers every probe, so only the
/// missing container identity keeps its launch from resolving an execution.
#[cfg(test)]
pub(super) fn apple_container_instance(
    root: &std::path::Path,
    tool: &str,
) -> (crate::session::test_support::EnvGuard, Instance) {
    crate::session::config::update_config(|config| {
        config.sandbox.container_runtime = crate::session::ContainerRuntimeName::AppleContainer;
    })
    .unwrap();
    let path = crate::session::test_support::install_login_shell_path_command(
        root,
        "container",
        r#"#!/bin/sh
if [ "$1" = inspect ]; then
  printf '[{"id":"aoe-apple","configuration":{"mounts":[]}}]'
  exit
fi
for last; do :; done
case "$last" in
  -0) printf 'HOME=/root\0PATH=/usr/bin:/bin\0' ;;
  *) printf '%s\n' "$last" ;;
esac
"#,
    );
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let mut inst = tool_instance(tool, project.to_str().unwrap());
    inst.sandbox_info = Some(test_sandbox("aoe-apple", Some("/workspace/project")));
    admit_sandbox_fixture(&inst);
    (path, inst)
}

#[cfg(unix)]
pub fn install_running_codex_sandbox(
    root: &std::path::Path,
    inst: &Instance,
    container_workdir: &str,
    rollout: Option<(&str, &str)>,
) -> crate::session::test_support::EnvGuard {
    use std::os::unix::fs::PermissionsExt;
    let name = &inst.sandbox_info.as_ref().unwrap().container_name;
    admit_sandbox_fixture(inst);
    let mut built = inst.clone();
    built.sandbox_info.as_mut().unwrap().container_workdir = Some(container_workdir.into());
    let config = built.build_container_config_for_test().unwrap();
    let transport = install_container_transport(root, name, &config.volumes);
    std::fs::copy(
        root.join("native-bin/prime-agent"),
        root.join("native-bin/codex"),
    )
    .unwrap();
    let store = inst.sandbox_capture_store_dir().unwrap();
    std::fs::write(
        store.join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"t"}}"#,
    )
    .unwrap();
    if let Some((sid, cwd)) = rollout {
        let day = store.join("sessions/2026/11/08");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join(format!("rollout-2026-11-08T12-00-00-{sid}.jsonl")),
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid}\",\"cwd\":\"{cwd}\"}}}}\n"),
        )
        .unwrap();
    }
    // The container's own state, which the transport fixture does not model.
    let bin = root.join("running-container");
    std::fs::create_dir_all(&bin).unwrap();
    let runtime = bin.join("docker");
    let mounts = config.volumes.iter().map(|mount| {
        serde_json::json!({
            "Type": "bind", "Source": mount.host_path,
            "Destination": mount.container_path, "RW": !mount.read_only,
        })
    });
    std::fs::write(
        bin.join("inspect.json"),
        serde_json::json!([{
            "Id": format!("fixture:{name}"),
            "State": {"Running": true},
            "Mounts": mounts.collect::<Vec<_>>(),
        }])
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        &runtime,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n\
             'container inspect {name}') cat '{inspect}' ;;\n\
             'container inspect -f {{{{json .Config.Labels}}}} fixture:{name}') echo null ;;\n\
             'container inspect -f {{{{.State.Running}}}} {name}') echo true ;;\n\
             'container inspect -f {{{{.Id}}}} {name}') echo 'fixture:{name}' ;;\n\
             'container inspect -f {{{{.Config.WorkingDir}}}} {name}') echo '{container_workdir}' ;;\n\
             *sandbox-store-generation*) echo {generation} ;;\n\
             *{shared}*) echo 1 ;;\n\
             'container inspect -f {{{{index .Config.Labels'*) ;;\n\
             *) exec '{}' \"$@\" ;;\n\
             esac\n",
            root.join("transport/docker").display(),
            inspect = bin.join("inspect.json").display(),
            generation = crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION,
            shared = crate::containers::container_interface::SHARED_CREDENTIAL_MOUNTS_LABEL,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
    transport.and_set(
        "PATH",
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap(),
    )
}

#[cfg(test)]
pub(super) fn write_sidecar(instance_id: &str, sid: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let base = crate::hooks::hook_base_path();
    if !base.exists() {
        std::fs::create_dir_all(&base).expect("create hook base dir");
    }
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))
        .expect("set hook base mode 0700");
    let dir = crate::hooks::hook_status_dir(instance_id).expect("test id must be allowlist-safe");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .expect("set hook instance mode 0700");
    std::fs::write(dir.join("session_id"), sid).unwrap();
    dir
}

#[cfg(test)]
pub(super) fn seed_disk_for_sidecar_test(profile: &str, inst: &Instance) {
    let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
    let snapshot = inst.clone();
    storage
        .update(|i, g| {
            *i = vec![snapshot.clone()];
            *g = crate::session::GroupTree::new_with_groups(std::slice::from_ref(&snapshot), &[])
                .get_all_groups();
            Ok(())
        })
        .unwrap();
}

#[cfg(test)]
pub(super) const SIDECAR_TEST_FRESH_UUID: &str = "11111111-2222-4333-8444-555555555555";

#[cfg(test)]
pub(super) fn test_sandbox(name: &str, workdir: Option<&str>) -> SandboxInfo {
    SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "test-image".to_string(),
        container_name: name.to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: workdir.map(str::to_string),
        workspace_root_identity: None,
        container_runtime: None,
    }
}

#[cfg(test)]
pub(super) fn tool_instance(tool: &str, path: &str) -> Instance {
    let mut inst = Instance::new(tool, path);
    inst.tool = tool.to_string();
    inst
}
/// Mirror launch admission for hand-built sandbox fixtures without holding the
/// transition lock across the behavior under test.
#[cfg(unix)]
pub(crate) fn admit_sandbox_fixture(inst: &Instance) {
    let app = crate::session::get_app_dir().unwrap();
    for root in crate::migrations::v033_isolate_sandbox_content::instance_roots(inst).unwrap() {
        std::fs::create_dir_all(&root.path).unwrap();
        let roles: Vec<&str> = root.roles.iter().map(String::as_str).collect();
        crate::migrations::v033_isolate_sandbox_content::certify_test_content(
            &app, &inst.id, &root.path, &roles,
        )
        .unwrap();
    }
}

/// A live host Claude row under `root` whose launch reserved `sid` and whose
/// sidecar never confirmed it.
#[cfg(test)]
pub(super) fn reserved_claude_instance(root: &std::path::Path, sid: &str) -> Instance {
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let execution = ExecutionBinding {
        agent: "claude".into(),
        stores: vec![root.join("claude-store")],
        configuration: Vec::new(),
        cwd: cwd.clone(),
        cwd_filesystem: "host".into(),
        filesystem: "host".into(),
        exported_default_store: None,
    };
    let mut instance = Instance::new("reserved-claude", cwd.to_str().unwrap());
    instance.tool = "claude".into();
    instance.active_execution = Some(ActiveExecution {
        capture_plugin: None,
        launch_id: uuid::Uuid::new_v4().to_string(),
        binding: execution.clone(),
        capture: None,
        container: None,
        container_cwd: None,
    });
    instance.set_agent_conversation(
        Some(sid.into()),
        Some(ConversationBinding {
            session_id: sid.into(),
            execution: Some(execution),
            provenance: ConversationProvenance::Preallocated,
            transcript_path: None,
        }),
        None,
    );
    instance
}

/// Write `sid`'s transcript into the store and cwd `instance` was launched with.
#[cfg(test)]
pub(super) fn write_reserved_claude_transcript(instance: &Instance, sid: &str) {
    let execution = &instance.active_execution.as_ref().unwrap().binding;
    let dir = execution.stores[0].join("projects").join(
        crate::session::capture::encode_claude_project_path(&execution.cwd.to_string_lossy()),
    );
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{sid}.jsonl")), "{}\n").unwrap();
}

/// Seed a resumable Claude conversation in the isolated native store.
pub fn seed_claude_transcript(instance: &mut Instance, sid: &str) {
    let home = std::env::var("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| dirs::home_dir().expect("home dir").join(".claude"));
    let canonical = std::fs::canonicalize(&instance.project_path)
        .unwrap_or_else(|_| std::path::PathBuf::from(&instance.project_path));
    let dir = home
        .join("projects")
        .join(crate::session::capture::encode_claude_project_path(
            &canonical.to_string_lossy(),
        ));
    std::fs::create_dir_all(&dir).expect("create claude project dir");
    std::fs::write(dir.join(format!("{sid}.jsonl")), "seed\n").expect("write transcript");
    let binding = instance.asserted_resume_binding(sid, None).unwrap();
    instance.set_agent_conversation(Some(sid.into()), Some(binding), None);
}
