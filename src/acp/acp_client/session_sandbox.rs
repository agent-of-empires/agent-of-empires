//! The container a sandboxed session runs in, and the `docker exec` argv the
//! agent command is wrapped in.

use crate::acp::fs_handler::SandboxPathMap;
use crate::containers::container_interface::VolumeMount;
use crate::containers::RuntimeExecutionSnapshot;
use crate::session::{SandboxInfo, WorkspaceInfo};
use anyhow::Context as _;
use std::path::{Path, PathBuf};

use super::errors::AcpError;
use super::spawn::{
    adapter_default_env_pairs, allowlisted_env_pairs, allowlisted_env_pairs_for,
    is_host_only_path_env, request_env_denyreason, SpawnConfig,
};

const SAVE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

const REPLY_RECORDS_SCRIPT: &str = r#"c=$(printenv "$1")
[ -n "$c" ] || c=$HOME/$2
for f in "$c/$3"/*/"$4"; do
  [ -f "$f" ] || continue
  n=$(grep -n -m 1 -F -- "$5" "$f") || { [ $? -eq 1 ] && continue; exit 2; }
  tail -n "+${n%%:*}" "$f" || exit
done
"#;

/// Claude saves a reply block by block, each on its own line with the same id, and always
/// has more to come after a thinking block.
fn has_whole_reply(records: &[u8], reply_id: &str) -> bool {
    let records: Result<Vec<serde_json::Value>, _> = records
        .split(|byte| *byte == b'\n')
        .filter(|record| !record.is_empty())
        .map(serde_json::from_slice)
        .collect();
    let Ok(records) = records else {
        return false;
    };
    let blocks: Vec<_> = records
        .iter()
        .map(|record| &record["message"])
        .filter(|message| message["id"] == reply_id)
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter_map(|block| block["type"].as_str())
        .collect();
    blocks.contains(&"text") && !blocks.ends_with(&["thinking"])
}

/// Sandbox handles a connection task needs to route ACP fs/* and
/// terminal/* requests across the container boundary.
#[derive(Debug, Clone)]
pub struct SessionSandbox {
    pub container_name: String,
    pub container_workdir: PathBuf,
    /// Snapshot of the session's sandbox info, used to re-resolve env on
    /// every `terminal/create` so the agent's shell commands see the same
    /// env entries (including any rotated host values) as the interactive
    /// tmux pane.
    pub sandbox_info: SandboxInfo,
    /// Profile the session was created under. Required for
    /// `resolved_sandbox_config` to pick up per-profile env overrides.
    pub source_profile: Option<String>,
    /// Where `resolved_sandbox_config` reads repo-local overrides; see
    /// `SpawnRequest::config_path`.
    pub config_path: PathBuf,
}

impl SessionSandbox {
    /// Path-map entries cover only the workspace volume(s) the container was
    /// built with; see `docs/acp.md` for the agent-config and `extra_volumes`
    /// limitations.
    pub fn from_info(
        sandbox: &SandboxInfo,
        project_path: &Path,
        config_path: &Path,
        source_profile: Option<String>,
    ) -> Result<(Self, SandboxPathMap), AcpError> {
        let layout = SandboxLayout::resolve(sandbox, project_path, None)?;
        let mounts: Vec<(PathBuf, PathBuf)> = layout
            .volumes
            .into_iter()
            .map(|v| (PathBuf::from(v.container_path), PathBuf::from(v.host_path)))
            .collect();
        Ok((
            Self {
                container_name: sandbox.container_name.clone(),
                container_workdir: PathBuf::from(layout.container_workdir),
                sandbox_info: sandbox.clone(),
                source_profile,
                config_path: config_path.to_path_buf(),
            },
            SandboxPathMap::new(mounts),
        ))
    }

    /// Blocking. A failure to tell counts as not saved.
    pub fn has_saved(&self, agent_key: &str, conversation_id: &str, reply_id: &str) -> bool {
        use crate::session::capture::store;
        let container = self
            .sandbox_info
            .container_id
            .as_ref()
            .unwrap_or(&self.container_name);
        let check = || -> anyhow::Result<()> {
            let declared =
                store::declared_store(agent_key).context("the agent declares no store")?;
            let layout = declared
                .transcript_layout()
                .context("the agent declares no transcript")?;
            let args = [
                "/bin/sh",
                "-c",
                REPLY_RECORDS_SCRIPT,
                "sh",
                &declared.config_dir_env,
                &declared.default_dir,
                layout.directory,
                &store::transcript_name(layout, conversation_id)?,
                &format!("\"id\":{}", serde_json::to_string(reply_id)?),
            ]
            .map(String::from);
            let runtime = crate::containers::get_container_runtime();
            let output = RuntimeExecutionSnapshot::capture(&runtime)?.exec_output(
                container,
                &args,
                SAVE_CHECK_TIMEOUT,
            )?;
            anyhow::ensure!(
                output.status.success(),
                "container exec failed, {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            anyhow::ensure!(
                has_whole_reply(&output.stdout, reply_id),
                "latest reply not in a saved transcript: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            Ok(())
        };
        check()
            .inspect_err(|error| {
                tracing::debug!(target: "acp.supervisor", %container, %error,
                    "sandbox conversation not confirmed saved");
            })
            .is_ok()
    }

    /// Re-resolved on every `terminal/create` so rotated host values reach the
    /// agent's shell commands without a container recreate. A missing
    /// `source_profile` (legacy `WorkerRecord`) warns rather than failing, which
    /// would break `terminal/create` for an otherwise healthy session.
    pub fn current_env_entries(&self) -> Vec<crate::containers::container_interface::EnvEntry> {
        let profile = match self.source_profile.as_deref() {
            Some(p) => p,
            None => {
                tracing::warn!(
                    target: "acp.terminal",
                    container = %self.container_name,
                    "SessionSandbox has no source_profile (likely a legacy WorkerRecord); \
                     resolving terminal/create env against the global default profile"
                );
                ""
            }
        };
        let sandbox_config =
            crate::session::environment::resolved_sandbox_config(profile, &self.config_path);
        crate::session::environment::collect_environment(&sandbox_config, &self.sandbox_info)
    }
}

/// The workspace volumes a session's container was built with and the workdir it runs in.
pub(crate) struct SandboxLayout {
    pub(crate) volumes: Vec<VolumeMount>,
    pub(crate) container_workdir: String,
}

impl SandboxLayout {
    /// Blocking: without a pinned workdir it asks the container runtime. Pass the
    /// session's `workspace_info` so the volumes match the ones its container was created with.
    pub(crate) fn resolve(
        sandbox: &SandboxInfo,
        project_path: &Path,
        workspace: Option<&WorkspaceInfo>,
    ) -> Result<Self, AcpError> {
        Self::resolve_with(sandbox, project_path, workspace, known_container_workdir)
    }

    /// [`Self::resolve`] with the workdir source chosen by the caller.
    pub(crate) fn resolve_with(
        sandbox: &SandboxInfo,
        project_path: &Path,
        workspace: Option<&WorkspaceInfo>,
        known_workdir: impl FnOnce(&SandboxInfo) -> Option<String>,
    ) -> Result<Self, AcpError> {
        use crate::session::config::container_config::{
            compute_volume_paths, compute_workspace_volume_paths,
        };
        let (volumes, computed_workdir) = match workspace {
            Some(workspace) => compute_workspace_volume_paths(project_path, workspace),
            None => compute_volume_paths(project_path, &project_path.to_string_lossy()),
        }
        .map_err(|e| AcpError::Spawn(format!("compute container workdir: {e}")))?;
        let container_workdir = known_workdir(sandbox).unwrap_or(computed_workdir);
        Ok(Self {
            volumes,
            container_workdir,
        })
    }
}

/// The workdir the container was created with. `compute_volume_paths` collapses to
/// `/workspace/<basename>` once a worktree's git linkage breaks, naming a path the
/// container never mounted (#2414), so the create-time pin, then the live container,
/// outrank a recompute.
pub(crate) fn known_container_workdir(sandbox: &SandboxInfo) -> Option<String> {
    sandbox.container_workdir.clone().or_else(|| {
        crate::containers::get_container_runtime().container_working_dir(&sandbox.container_name)
    })
}

/// `docker_binary` is `argv[0]` (docker/podman). Export `inherit_env` so the
/// `-e KEY` flags in `docker_args` forward those values into the container.
pub(super) struct SandboxArgv {
    pub(super) docker_binary: String,
    pub(super) docker_args: Vec<String>,
    pub(super) exec_prefix_len: usize,
    pub(super) inherit_env: Vec<(String, String)>,
    /// Attach to whatever launches `docker_args`, which name it as an env-file.
    pub(super) target_env: Option<crate::containers::container_interface::TargetEnvFile>,
}

impl SandboxArgv {
    // Only the shell running in the launch environment can report absence. A failed runtime
    // invocation (including a missing workdir) provides no connector evidence.
    fn connector_absent(
        &self,
        mut probe: std::process::Command,
        candidates: &[&str],
    ) -> Result<bool, AcpError> {
        probe
            .args(&self.docker_args[..self.exec_prefix_len])
            .args([
                "/bin/sh",
                "-c",
                concat!(
                    r#"for name do command -v -- "$name" >/dev/null 2>&1 && exit 0; done; "#,
                    r#"printf 'aoe-connector-absent\n'"#,
                ),
                "aoe-connector-probe",
            ])
            .args(candidates)
            .stdin(std::process::Stdio::null());
        if self
            .target_env
            .as_ref()
            .is_some_and(|file| file.attach(&mut probe).is_err())
        {
            return Ok(false);
        }
        let output = crate::session::capture::run_with_timeout_limit(
            probe,
            std::time::Duration::from_secs(3),
            "sandbox connector lookup",
            64,
        );
        if let Some(file) = &self.target_env {
            file.rewind()
                .map_err(|error| AcpError::Spawn(error.to_string()))?;
        }
        Ok(output.is_ok_and(|bytes| bytes.as_slice() == b"aoe-connector-absent\n"))
    }

    pub(super) async fn check_connector(
        self,
        config: &SpawnConfig,
        session_id: &str,
        runner: &std::process::Command,
        agent_env: &[(String, String)],
    ) -> Result<Self, AcpError> {
        use crate::acp::adapters::AdapterRef;

        // Let neutral-boot proxy attempts take their existing path; their raw retry checks the
        // actual fallback connector. Prime has its own probe and launch wrapper.
        if config.uses_native_prime()
            || config
                .proxy
                .as_ref()
                .is_some_and(|proxy| proxy.failure_policy == super::ProxyFailurePolicy::NeutralBoot)
        {
            return Ok(self);
        }
        let binary = config.spec.command.clone();
        let staged = match config.spec.adapter_ref() {
            Some(AdapterRef::Plugin(adapter)) => Some(adapter.container_binary()),
            _ if crate::acp::install_hints::install_hint_for(&binary).is_some() => None,
            _ => return Ok(self),
        };
        let Some(lease) = config.launch_lease.as_ref() else {
            return Ok(self);
        };
        let Some(admission) = lease.admission() else {
            return Ok(self);
        };
        let admit = || async {
            use crate::acp::supervisor::{with_durable_launch, SupervisorError};
            with_durable_launch(Some(admission.clone()), session_id.to_owned(), || Ok(()))
                .await
                .map_err(|error| match error {
                    SupervisorError::Acp(error) => error,
                    SupervisorError::RegistryBusy => AcpError::RegistryBusy,
                    error => AcpError::Spawn(error.to_string()),
                })
        };
        admit().await?;
        let mut probe = std::process::Command::new(&self.docker_binary);
        probe
            .env_clear()
            .envs(
                runner
                    .get_envs()
                    .filter_map(|(key, value)| Some((key, value?))),
            )
            .env_remove(crate::process::runner::ACP_AGENT_ENV)
            .envs(agent_env.iter().map(|(key, value)| (key, value)))
            .current_dir(&config.cwd);
        let cancellation = lease.cancellation().clone();
        let (argv, missing) = tokio::task::spawn_blocking(move || {
            if cancellation.is_cancelled() {
                return Ok((self, None));
            }
            let names = [binary.as_str(), staged.as_deref().unwrap_or(&binary)];
            let absent =
                self.connector_absent(probe, &names[..1 + usize::from(staged.is_some())])?;
            Ok::<_, AcpError>((self, absent.then_some(binary)))
        })
        .await
        .map_err(|error| AcpError::Spawn(format!("sandbox connector lookup: {error}")))??;
        if let Some(binary) = missing {
            admit().await?;
            if !lease.cancellation().is_cancelled() {
                return Err(AcpError::ConnectorMissing(format!(
                    "binary `{binary}` not found on the sandbox's PATH"
                )));
            }
        }
        Ok(argv)
    }
}

/// Docker proxies the agent's stdio across the container boundary. Mirrors the
/// tmux view's env handling so the same `sandbox.environment` and `extra_env`
/// entries take effect. `container_workdir` comes pre-computed from
/// `SessionSandbox::from_info`.
pub(super) fn build_sandbox_docker_argv(
    config: &SpawnConfig,
    sandbox: &SandboxInfo,
    container_workdir: &str,
) -> Result<SandboxArgv, AcpError> {
    use crate::acp::adapters::AdapterRef;
    use crate::containers::container_interface::{docker_env_args, TargetEnvFile};

    let runtime = crate::containers::get_container_runtime();
    let docker_binary = runtime.base.binary.to_string();

    let profile_for_env = config.source_profile.as_deref().unwrap_or("");
    let sandbox_config =
        crate::session::environment::resolved_sandbox_config(profile_for_env, &config.config_path);
    let mut env_entries =
        crate::session::environment::collect_environment(&sandbox_config, sandbox);
    // Bind-mounted at the fixed container path by build_container_config;
    // export it so the agent writes viewable artifacts there (#2587).
    env_entries.push(crate::containers::EnvEntry::Literal {
        key: crate::session::artifacts::ARTIFACT_DIR_ENV.to_string(),
        value: crate::session::artifacts::CONTAINER_ARTIFACT_DIR.to_string(),
    });

    let mut docker_args: Vec<String> = vec![
        "exec".into(),
        "-i".into(),
        "-w".into(),
        container_workdir.to_string(),
    ];
    // First claim wins, so the sandbox config below outranks both auth sources.
    let mut seen_keys: std::collections::HashSet<String> =
        env_entries.iter().map(|e| e.key().to_string()).collect();
    let environment = docker_env_args(&env_entries);
    docker_args.extend(environment.argv);
    let target_env = TargetEnvFile::create(&environment.target_env)
        .map_err(|error| AcpError::Spawn(error.to_string()))?;
    let mut inherit_env: Vec<(String, String)> = environment.inherit;

    // The request's auth payload (`provider_env`) is claimed ahead of the
    // per-adapter allowlist (#3238), mirroring the non-sandboxed paths where
    // `provider_env` is applied last and so wins a shared key. Denied keys and
    // host-only paths (which name nothing inside the container) never cross.
    // docker forwards only a name handed to it via `-e`, so the value is set on
    // the runner via `inherit_env` and the key alone goes in the argv.
    for ClaimedEnv {
        key,
        value,
        forwards,
    } in claim_launch_env(
        &mut seen_keys,
        &config.provider_env,
        allowlisted_env_pairs(config),
        adapter_default_env_pairs(&config.spec),
        config.spec.host_only_env(),
    ) {
        if forwards {
            docker_args.push("-e".into());
            docker_args.push(key.clone());
            inherit_env.push((key, value));
        } else {
            // Only a key the sandbox env did not already claim is really
            // dropped: `docker_env_args` already forwarded a claimed one.
            tracing::warn!(
                target: "acp",
                key = %key,
                reason = "names a host path and nothing inside the container",
                "dropping host-only path variable from a sandboxed launch"
            );
        }
    }

    // Minted MCP credentials: the key alone goes in the argv, which other local users can
    // read, and the value reaches docker through the runner's environment.
    for (key, value) in &config.mcp_credentials {
        docker_args.push("-e".into());
        docker_args.push(key.clone());
        inherit_env.push((key.clone(), value.clone()));
    }

    docker_args.push(
        sandbox
            .container_id
            .as_ref()
            .unwrap_or(&sandbox.container_name)
            .clone(),
    );
    let exec_prefix_len = docker_args.len();
    match config.spec.adapter_ref() {
        Some(AdapterRef::Plugin(adapter)) => {
            docker_args.extend(adapter.container_argv(&config.spec.args));
        }
        _ => {
            docker_args.push(config.spec.command.clone());
            docker_args.extend(config.spec.args.iter().cloned());
        }
    }

    Ok(SandboxArgv {
        docker_binary,
        docker_args,
        exec_prefix_len,
        inherit_env,
        target_env,
    })
}

/// One variable a sandboxed launch claims from the request or the adapter allowlist.
pub(super) struct ClaimedEnv {
    pub(super) key: String,
    pub(super) value: String,
    /// `false` for a host-only path, which the launch drops instead of forwarding.
    pub(super) forwards: bool,
}

/// The variables a sandboxed launch takes beyond the sandbox environment, in claim order:
/// the request's `provider_env` (minus denied keys), then the adapter allowlist. `claimed`
/// holds the keys already taken, the sandbox environment's among them; the first claim of a
/// key wins even when its value is empty, so a later source never fills it in. `defaults` are
/// AoE's own adapter defaults, claimed last so any explicit value wins. The one resolution
/// shared by the launch's argv and the launch-authentication admission. `host_only` are the
/// keys a plugin declared meaningless in a container.
pub(super) fn claim_launch_env(
    claimed: &mut std::collections::HashSet<String>,
    request: &[(String, String)],
    allowlist: Vec<(String, String)>,
    defaults: Vec<(String, String)>,
    host_only: &[String],
) -> Vec<ClaimedEnv> {
    let request = request
        .iter()
        .filter(|&(key, _)| request_env_denyreason(key).is_none())
        .cloned();
    request
        .chain(allowlist)
        .chain(defaults)
        .filter(|(key, _)| claimed.insert(key.clone()))
        .map(|(key, value)| ClaimedEnv {
            forwards: forwards_into_container(&key, host_only),
            key,
            value,
        })
        .collect()
}

/// The environment a sandboxed launch of the adapter `spec` runs with, as far as its
/// authentication is concerned: `sandbox_env` first, then what `claim_launch_env` forwards
/// of the request's `provider_env`, the allowlisted host variables the daemon has set and the
/// adapter's defaults (a plugin's may carry the credential).
/// Resolved in memory for the admission check; the request's values are never stored.
pub fn effective_launch_env(
    sandbox_env: &[crate::containers::EnvEntry],
    request: &[(String, String)],
    spec: Option<&crate::acp::AgentSpec>,
) -> Vec<crate::containers::EnvEntry> {
    let mut claimed = sandbox_env.iter().map(|e| e.key().to_string()).collect();
    let forwarded = claim_launch_env(
        &mut claimed,
        request,
        allowlisted_env_pairs_for(spec.and_then(|s| s.env_allowlist.as_deref())),
        spec.map_or_else(Vec::new, adapter_default_env_pairs),
        spec.map_or(&[], |s| s.host_only_env()),
    )
    .into_iter()
    .filter(|c| c.forwards)
    .map(|c| crate::containers::EnvEntry::Inherit {
        key: c.key,
        value: c.value,
    });
    sandbox_env.iter().cloned().chain(forwarded).collect()
}

/// A path-valued key names nothing inside the container, so a sandboxed launch
/// drops it. `docs/structured-view.md` documents the drop; the caller names the
/// key and the reason in the log, at the point the value is actually lost.
fn forwards_into_container(key: &str, host_only: &[String]) -> bool {
    !is_host_only_path_env(key, host_only)
}

/// The `cwd` for `session/new` / `session/load` / `session/fork`. A sandboxed
/// agent runs in the container, where the host project path does not exist and
/// is rejected as "'cwd' does not exist on the machine running the agent"
/// (#2871). Non-sandbox sessions keep the host `cwd`.
pub(super) fn agent_request_cwd(
    container_workdir: Option<&std::path::Path>,
    host_cwd: &std::path::Path,
) -> PathBuf {
    container_workdir.unwrap_or(host_cwd).to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::test_helpers::env_test_spawn_config;

    fn sandbox(container_name: &str, container_workdir: Option<&str>) -> SandboxInfo {
        SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "alpine:latest".into(),
            container_name: container_name.into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: container_workdir.map(str::to_string),
            workspace_root_identity: None,
        }
    }

    /// Sandboxed spawn config for `container`, wrapping the default host one.
    fn sandbox_config(cwd: &std::path::Path, info: &SandboxInfo) -> SpawnConfig {
        let mut config = env_test_spawn_config(cwd.to_path_buf());
        config.sandbox_info = Some(info.clone());
        config
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_lookup_requires_positive_absence_from_the_launch_workdir() {
        use crate::containers::container_interface::TargetEnvFile;
        use crate::session::environment::CONTAINER_EXEC_ENV_PATH;
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("podman");
        // The fake CLI consumes the shared descriptor and exports only the guest PATH.
        std::fs::write(
            &script,
            "[ \"$1 $2 $3 $5 $6\" = 'exec -i -w --env-file /dev/fd/9' ] || exit 125\n\
             cd \"$4\" || exit 125\n\
             IFS= read -r entry <&9 && [ \"$entry\" = PATH=bin ] || exit 125\n\
             export \"$entry\"\n\
             if [ \"$7\" != guest ]; then printf 'aoe-connector-absent\\n'; exit 127; fi\n\
             shift 7\nexec \"$@\"\n",
        )
        .unwrap();
        let argv = |workdir: &Path, guest: &str| SandboxArgv {
            docker_binary: "/bin/sh".into(),
            docker_args: vec![
                "exec".into(),
                "-i".into(),
                "-w".into(),
                workdir.to_str().unwrap().into(),
                "--env-file".into(),
                CONTAINER_EXEC_ENV_PATH.into(),
                guest.into(),
                "gemini".into(),
            ],
            exec_prefix_len: 7,
            inherit_env: Vec::new(),
            target_env: TargetEnvFile::create(&[("PATH".into(), "bin".into())]).unwrap(),
        };
        let lookup = |argv: &SandboxArgv| {
            let mut probe = std::process::Command::new(&argv.docker_binary);
            probe.arg(&script).env_clear().env("PATH", "client-path");
            argv.connector_absent(probe, &["gemini"]).unwrap()
        };
        let guest = argv(tmp.path(), "guest");
        assert!(lookup(&guest));
        assert!(
            lookup(&guest),
            "the real launch must be able to reread the env file"
        );
        assert!(!lookup(&argv(&tmp.path().join("gone"), "guest")));
        assert!(!lookup(&argv(tmp.path(), "denied")));
        std::fs::create_dir(tmp.path().join("bin")).unwrap();
        let binary = tmp.path().join("bin/gemini");
        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!lookup(&guest));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn only_a_transcript_with_the_latest_reply_counts_as_saved() {
        use crate::session::capture::store;
        use crate::session::test_support::{
            isolate_app_dir, local_exec_container_runtime, write_script, EnvGuard,
        };
        let _app = isolate_app_dir();
        let tmp = tempfile::tempdir().unwrap();
        let (_runtime, _, failing) = local_exec_container_runtime(tmp.path());
        let config_dir = tmp.path().join("claude config");
        let _env = EnvGuard::set(&[("CLAUDE_CONFIG_DIR", &config_dir)]).and_set("HOME", tmp.path());
        let info = sandbox("aoe-sandbox-saved01", Some("/workspace/proj"));
        let (resources, _map) =
            SessionSandbox::from_info(&info, tmp.path(), tmp.path(), None).unwrap();
        let layout = store::transcript_layout("claude").unwrap();
        let earlier = concat!(
            r#"{"message":{"id":"msg_1","content":[{"type":"text","text":"a"}]}}"#,
            "\n",
            r#"{"message":{"id":"msg_20","content":[{"type":"text","text":"b"}]}}"#,
        );
        let thinking = concat!(
            r#"{"type":"data-flow-records","records":[{"response_id":"msg_2"}]}"#,
            "\n",
            r#"{"message":{"id":"msg_2","content":[{"type":"thinking","thinking":"c"}]}}"#,
        );
        let latest = r#"{"message":{"id":"msg_2","content":[{"type":"text","text":"c"}]}}"#;
        let in_text = &latest[..latest.len() - 6];
        let last_brace = latest.strip_suffix('}').unwrap();
        let whole = format!("{thinking}\n{latest}\n{{\"type\":\"system\"}}\n");
        let rest_missing = format!("{whole}{thinking}");
        let cut_early = format!("{whole}{{\"message\":{{");
        let cut_then_more = format!("{cut_early}\n{{\"type\":\"system\"}}\n");
        let quoted =
            r#"{"message":{"id":"msg_9","content":[{"type":"text","of":{"id":"msg_2"}}]}}"#;
        for (case, written, exec_fails, saved) in [
            ("missing", None, false, false),
            ("empty", Some(("sid", "")), false, false),
            (
                "another conversation",
                Some(("other", latest)),
                false,
                false,
            ),
            ("without the reply", Some(("sid", earlier)), false, false),
            ("only its thinking", Some(("sid", thinking)), false, false),
            ("cut off in the text", Some(("sid", in_text)), false, false),
            ("no last brace", Some(("sid", last_brace)), false, false),
            (
                "rest cut before id",
                Some(("sid", &cut_early)),
                false,
                false,
            ),
            (
                "cut, then more",
                Some(("sid", &cut_then_more)),
                false,
                false,
            ),
            ("rest missing", Some(("sid", &rest_missing)), false, false),
            ("another reply", Some(("sid", quoted)), false, false),
            ("saved", Some(("sid", &whole)), false, true),
            ("exec fails", Some(("sid", latest)), true, false),
        ] {
            _ = std::fs::remove_dir_all(&config_dir);
            if let Some((id, contents)) = written {
                let path = store::transcript_path(layout, &config_dir, "/any/project", id);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, contents).unwrap();
            }
            if exec_fails {
                std::fs::write(&failing, "").unwrap();
            }
            let got = resources.has_saved("claude", "sid", "msg_2");
            assert_eq!(got, saved, "{case}");
        }
        std::fs::remove_file(&failing).unwrap();
        std::fs::rename(&config_dir, tmp.path().join(".claude")).unwrap();
        let _env = _env.and_unset(&["CLAUDE_CONFIG_DIR"]);
        assert!(
            resources.has_saved("claude", "sid", "msg_2"),
            "default folder"
        );
        let bin = tmp.path().join("runtime-bin");
        let other = tmp.path().join(".claude/projects/other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("sid.jsonl"), earlier).unwrap();
        assert!(
            resources.has_saved("claude", "sid", "msg_2"),
            "another project without the reply"
        );
        let grep = bin.join("grep");
        write_script(
            &grep,
            "case \"$*\" in */other/*) exit 2;; esac; PATH=${PATH#*:}; exec grep \"$@\"",
        );
        assert!(
            !resources.has_saved("claude", "sid", "msg_2"),
            "another project can't be read"
        );
        std::fs::remove_file(grep).unwrap();
        write_script(&bin.join("tail"), &format!("echo '{latest}'; exit 1"));
        assert!(
            !resources.has_saved("claude", "sid", "msg_2"),
            "read fails after the reply's text"
        );
    }

    /// #2414: the create-time pin must beat a live recompute, which collapses
    /// to `/workspace/<basename>` once the worktree's git linkage breaks.
    #[test]
    fn container_workdir_pin_and_agent_request_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        // Orphaned worktree: a `.git` file whose gitdir points nowhere.
        let worktree = tmp.path().join("repo-worktrees").join("feature");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            "gitdir: ../../does-not-exist/.git/worktrees/feature\n",
        )
        .unwrap();
        let info = sandbox(
            "aoe-sandbox-pinned1",
            Some("/workspace/repo-worktrees/feature"),
        );

        let (resources, _map) =
            SessionSandbox::from_info(&info, &worktree, &worktree, None).unwrap();
        assert_eq!(
            resources.container_workdir,
            PathBuf::from("/workspace/repo-worktrees/feature"),
        );

        // The pin is load-bearing: the recompute names a path never mounted.
        let (_volumes, computed) = crate::session::config::container_config::compute_volume_paths(
            &worktree,
            &worktree.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(computed, "/workspace/feature");

        // #2871: a sandboxed agent runs in-container, so session/new|load|fork
        // must carry the container workdir, not the host path.
        {
            let host = PathBuf::from("/scm/aoe/../aoe-worktrees/bohemians");
            let container = PathBuf::from("/workspace/bohemians");
            assert_eq!(
                agent_request_cwd(Some(container.as_path()), &host),
                container
            );
            assert_eq!(agent_request_cwd(None, &host), host);
        }
    }

    /// A proxy wraps the whole `docker exec` line, so the container still
    /// receives the adapter argv with spaces and quotes intact.
    #[test]
    fn proxy_wraps_the_docker_exec_argv() {
        let tmp = tempfile::tempdir().unwrap();
        let info = sandbox("aoe-sandbox-abc12345", None);
        let mut config = sandbox_config(tmp.path(), &info);
        config.spec.args = vec!["a b".into(), "it's \"x\"".into()];
        let sandbox_argv = build_sandbox_docker_argv(&config, &info, "/workspace/proj").unwrap();
        let proxy = crate::acp::acp_client::ProxySpec {
            plugin_id: "p".into(),
            command: "/opt/proxy".into(),
            args: vec!["--x".into()],
            failure_policy: crate::acp::acp_client::ProxyFailurePolicy::Refuse,
            display_name: "P".into(),
            compat: Default::default(),
            adapter: Default::default(),
            bundled: None,
        };

        let argv = super::super::runner::agent_argv(
            Some(&proxy),
            &sandbox_argv.docker_binary,
            &sandbox_argv.docker_args,
        );

        assert_eq!(
            argv[..3],
            ["/opt/proxy", "--x", sandbox_argv.docker_binary.as_str()]
        );
        assert_eq!(argv[3..], sandbox_argv.docker_args[..]);
        assert_eq!(argv[argv.len() - 2..], ["a b", "it's \"x\""]);
    }

    /// The agent command is wrapped as `docker exec -i -w <workdir> ... <container>
    /// <argv>`, with a literal env entry delivered only through the env-file.
    #[test]
    fn build_sandbox_docker_argv_wraps_agent_in_docker_exec() {
        let tmp = tempfile::tempdir().unwrap();
        let mut info = sandbox("aoe-sandbox-abc12345", None);
        info.extra_env = Some(vec!["MY_LITERAL=hello".into()]);
        let mut config = sandbox_config(tmp.path(), &info);
        config.spec.args = vec!["--stdio".into()];

        let argv = build_sandbox_docker_argv(&config, &info, "/workspace/proj").unwrap();

        assert!(
            argv.docker_binary == "docker" || argv.docker_binary == "podman",
            "{:?}",
            argv.docker_binary
        );
        assert_eq!(argv.docker_args[..3], ["exec", "-i", "-w"]);
        let container = argv
            .docker_args
            .iter()
            .position(|a| a == "aoe-sandbox-abc12345")
            .expect("container name in argv");
        assert_eq!(
            argv.docker_args[container + 1..],
            ["claude-agent-acp", "--stdio"]
        );
        assert_delivered_by_env_file(&argv, "MY_LITERAL", "hello");
    }

    /// A plugin's connector runs under its own name once installed and from the image until then.
    /// The bundled agent a neutral boot falls back to always gets the image's copy.
    #[cfg(unix)]
    #[test]
    fn a_plugins_container_copy_never_stands_in_for_the_images() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let info = sandbox("aoe-sandbox-own-copy", None);
        let mut config = sandbox_config(tmp.path(), &info);
        config.spec.command = "zeta-acp".into();
        config.spec.args = vec!["a b".into()];
        let adapter = crate::acp::adapters::PluginAdapter {
            plugin_id: "acme.zeta".into(),
            plugin_dir: "/nonexistent".into(),
            agent_id: "zeta".into(),
            binary: "zeta-acp".into(),
            args: Vec::new(),
            upstream_package: "@acme/zeta-acp".into(),
            upstream_pin: "1.0.0".into(),
            package_dir: "adapter".into(),
            agent_cli: None,
            granted_digest: None,
        };
        let own = adapter.container_binary();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let add = |name: &str, says: &str| {
            let path = bin.join(name);
            std::fs::write(&path, format!("#!/bin/sh\necho \"{says} $1\"\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let run = |config: &SpawnConfig| {
            let argv = build_sandbox_docker_argv(config, &info, "/workspace/proj").unwrap();
            let command = &argv.docker_args[argv.exec_prefix_len..];
            let output = std::process::Command::new("/usr/bin/env")
                .args(command)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        add("zeta-acp", "image");
        config.spec.plugin_adapter = Some(adapter);
        assert_eq!(run(&config), "image a b\n", "before an install");
        add(&own, "plugin");
        assert_eq!(run(&config), "plugin a b\n");
        config.spec.plugin_adapter = None;
        assert_eq!(run(&config), "image a b\n", "the bundled agent");
    }

    /// `-e KEY` names the credential, the value rides `inherit_env`, and the
    /// secret never appears in argv.
    fn assert_named_without_value(argv: &SandboxArgv, key: &str, value: &str) {
        assert!(
            argv.docker_args
                .windows(2)
                .any(|w| w[0] == "-e" && w[1] == key),
            "{key} must be named with `-e KEY`, got {:?}",
            argv.docker_args
        );
        assert!(
            !argv
                .docker_args
                .iter()
                .any(|a| a.starts_with(&format!("{key}="))),
            "{key} must not appear as `KEY=VALUE` in argv"
        );
        assert_eq!(
            argv.inherit_env
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str()),
            Some(value),
        );
    }

    /// The value is read back through the descriptor a real launch inherits.
    fn assert_delivered_by_env_file(argv: &SandboxArgv, key: &str, value: &str) {
        let env_file = argv
            .docker_args
            .iter()
            .position(|a| a == "--env-file")
            .expect("env-file named in argv");
        assert_eq!(argv.docker_args[env_file + 1], "/dev/fd/9");
        assert!(env_file + 1 < argv.exec_prefix_len);
        assert!(!argv.docker_args.iter().any(|a| a.contains(key)), "{key}");
        assert!(!argv.inherit_env.iter().any(|(k, _)| k == key), "{key}");

        let mut reader = std::process::Command::new("cat");
        reader.arg("/dev/fd/9");
        argv.target_env
            .as_ref()
            .expect("env-file attached")
            .attach(&mut reader)
            .unwrap();
        let output = String::from_utf8(reader.output().unwrap().stdout).unwrap();
        assert!(
            output.lines().any(|l| l == format!("{key}={value}")),
            "{output}"
        );
    }

    fn assert_absent(argv: &SandboxArgv, key: &str) {
        assert!(
            !argv.docker_args.iter().any(|a| a == key)
                && !argv
                    .docker_args
                    .iter()
                    .any(|a| a.starts_with(&format!("{key}=")))
                && !argv.inherit_env.iter().any(|(k, _)| k == key),
            "{key} must not cross the container boundary, got {:?}",
            argv.docker_args
        );
    }

    /// Minted MCP credentials cross as `-e KEY` with the value on the runner's environment,
    /// never in the `docker exec` argv, which other local users can read.
    #[test]
    fn build_sandbox_docker_argv_keeps_mcp_credentials_off_the_argv() {
        let tmp = tempfile::tempdir().unwrap();
        let info = sandbox("aoe-sandbox-mcpcred", None);
        let mut config = sandbox_config(tmp.path(), &info);
        config.agent_key = "claude-code".into();
        config.mcp_credentials = vec![
            (
                "AOE_PLUGIN_MCP_CRED_0a".to_string(),
                "fake-credential-a".to_string(),
            ),
            (
                "AOE_PLUGIN_MCP_CRED_0b".to_string(),
                "fake-credential-b".to_string(),
            ),
        ]
        .into();

        let argv = build_sandbox_docker_argv(&config, &info, "/workspace/proj").unwrap();

        for (key, value) in &config.mcp_credentials {
            assert_named_without_value(&argv, key, value);
            assert!(
                argv.inherit_env.contains(&(key.clone(), value.clone())),
                "{key}"
            );
            assert!(
                argv.docker_args.iter().all(|a| !a.contains(value.as_str())),
                "the value must not appear anywhere in argv: {:?}",
                argv.docker_args
            );
        }
    }

    /// #3238: the per-adapter `env_allowlist` must cross the boundary, but a
    /// host filesystem path resolves to nothing inside the container and a
    /// denied linker hook must be dropped even when allowlisted. `serial`
    /// because the cases set process-wide env.
    #[test]
    #[serial_test::serial]
    fn build_sandbox_docker_argv_applies_env_allowlist() {
        const HOST_ONLY: [&str; 8] = [
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
            "AOE_AGENT_SKILLS_DIR",
        ];
        let mut env: Vec<(&str, &str)> = HOST_ONLY.iter().map(|k| (*k, "/host/path")).collect();
        env.extend([
            ("OPENAI_API_KEY", "sk-openai"),
            ("ANTHROPIC_API_KEY", "sk-unrelated-anthropic"),
            ("LD_PRELOAD", "/tmp/evil.so"),
        ]);
        let _env = crate::session::test_support::EnvGuard::set(&env);

        let tmp = tempfile::tempdir().unwrap();
        let info = sandbox("aoe-sandbox-allowlist", None);
        let mut config = sandbox_config(tmp.path(), &info);
        config.spec.command = "codex-acp".into();
        let mut allowlist: Vec<String> = HOST_ONLY.iter().map(|k| (*k).to_string()).collect();
        allowlist.extend(["OPENAI_API_KEY".into(), "LD_PRELOAD".into()]);
        config.spec.env_allowlist = Some(allowlist);

        let argv = build_sandbox_docker_argv(&config, &info, "/workspace/proj").unwrap();

        // The value-typed allowlist entry crosses, so the assertions below
        // cannot pass on a function that forwards nothing at all.
        assert_named_without_value(&argv, "OPENAI_API_KEY", "sk-openai");
        for key in HOST_ONLY {
            assert_absent(&argv, key);
        }
        assert_absent(&argv, "LD_PRELOAD");
        assert_absent(&argv, "ANTHROPIC_API_KEY");
    }

    /// A plugin's env declaration governs its adapter: `host_only` keys stay out of the
    /// container like the built-in path keys, its defaults cross, and the built-in adapter
    /// defaults are not guessed from the command name.
    #[test]
    #[serial_test::serial]
    fn build_sandbox_docker_argv_applies_a_plugin_env_declaration() {
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("ZZ_TOKEN", "tok"),
            ("ZZ_HOME", "/host/zz"),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let info = sandbox("aoe-sandbox-plugin-env", None);
        let mut config = sandbox_config(tmp.path(), &info);
        config.spec.command = "claude-agent-acp".into();
        config.spec.env_allowlist = Some(vec!["ZZ_TOKEN".into(), "ZZ_HOME".into()]);
        config.spec.plugin_env = Some(aoe_plugin_api::agent_integration::AcpEnv {
            allowlist: vec!["ZZ_TOKEN".into(), "ZZ_HOME".into()],
            host_only: vec!["ZZ_HOME".into()],
            defaults: [("ZZ_REGION".to_string(), "eu".to_string())].into(),
        });

        let argv = build_sandbox_docker_argv(&config, &info, "/workspace/proj").unwrap();

        assert_named_without_value(&argv, "ZZ_TOKEN", "tok");
        assert_named_without_value(&argv, "ZZ_REGION", "eu");
        assert_absent(&argv, "ZZ_HOME");
        assert_absent(&argv, "CLAUDE_CODE_THINKING_DISPLAY");
        assert!(
            effective_launch_env(&[], &[], Some(&config.spec))
                .iter()
                .all(|entry| entry.key() != "ZZ_HOME"),
            "the admission drops a host-only key too"
        );
    }

    /// The request's `provider_env` must win a shared key over the adapter's
    /// ambient allowlist, matching the non-sandboxed paths. Before the ordering
    /// fix a session that selected its own credential silently ran under the
    /// operator's ambient one inside the container.
    #[test]
    #[serial_test::serial]
    fn build_sandbox_docker_argv_provider_env_beats_ambient_host_key() {
        let _env = crate::session::test_support::EnvGuard::set(&[(
            "ANTHROPIC_API_KEY",
            "sk-host-ambient",
        )]);
        let tmp = tempfile::tempdir().unwrap();
        let info = sandbox("aoe-sandbox-precedence", None);
        let mut config = sandbox_config(tmp.path(), &info);
        let reg = crate::acp::agent_registry::AgentRegistry::with_defaults();
        config.spec = reg.get("claude").expect("claude default").clone();
        config.provider_env = vec![("ANTHROPIC_API_KEY".into(), "sk-session-request".into())];

        let argv = build_sandbox_docker_argv(&config, &info, "/workspace/proj").unwrap();

        let values: Vec<&str> = argv
            .inherit_env
            .iter()
            .filter(|(k, _)| k == "ANTHROPIC_API_KEY")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(
            values,
            vec!["sk-session-request"],
            "the request credential must win and be forwarded exactly once"
        );
        // Never as `-e KEY=VALUE`, which would leak the secret into argv.
        assert_named_without_value(&argv, "ANTHROPIC_API_KEY", "sk-session-request");
    }

    #[test]
    fn build_sandbox_docker_argv_rejects_host_only_provider_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let info = sandbox("aoe-sandbox-provider-host-only", None);
        let mut config = sandbox_config(tmp.path(), &info);
        config.provider_env = vec![
            ("CODEX_HOME".into(), "/host/codex".into()),
            ("AWS_CONFIG_FILE".into(), "/host/aws".into()),
            ("ANTHROPIC_API_KEY".into(), "sk-request".into()),
        ];

        let argv = build_sandbox_docker_argv(&config, &info, "/workspace/proj").unwrap();

        assert_absent(&argv, "CODEX_HOME");
        assert_absent(&argv, "AWS_CONFIG_FILE");
        assert_named_without_value(&argv, "ANTHROPIC_API_KEY", "sk-request");
    }
}
