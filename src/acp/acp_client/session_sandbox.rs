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
    host_environment_denyreason, is_host_only_path_env, provider_env_denyreason,
    request_env_denyreason, SpawnConfig,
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

/// `docker_binary` is `argv[0]` (docker/podman). Runtime-owned names never take
/// a container value through the client's environment.
pub(super) struct SandboxArgv {
    pub(super) docker_binary: String,
    pub(super) docker_args: Vec<String>,
    pub(super) exec_prefix_len: usize,
    /// Set on whatever launches `docker_args`, which name these keys with `-e`: values with a
    /// line break or an encoded line exceeding the env-file limit.
    pub(super) client_env: Vec<(String, String)>,
    /// Attach to whatever launches `docker_args`, which name it as an env-file.
    pub(super) target_env: Option<crate::containers::container_interface::TargetEnvFile>,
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
    use crate::containers::container_interface::{docker_env_args, EnvEntry, TargetEnvFile};
    use crate::session::environment::container_env_file_entry_fits;

    let runtime = crate::containers::get_container_runtime();
    let docker_binary = runtime.base.binary.to_string();

    let profile_for_env = config.source_profile.as_deref().unwrap_or("");
    let sandbox_config =
        crate::session::environment::resolved_sandbox_config(profile_for_env, &config.config_path);
    let mut env_entries =
        crate::session::environment::collect_environment(&sandbox_config, sandbox);
    // The collected sandbox claims (including empty values) beat the artifact default
    // and all request, allowlist and adapter-default values.
    let mut seen_keys: std::collections::HashSet<String> = env_entries
        .iter()
        .map(|entry| entry.key().to_string())
        .collect();
    let artifact_key = crate::session::artifacts::ARTIFACT_DIR_ENV;
    if seen_keys.insert(artifact_key.to_string()) {
        env_entries.push(EnvEntry::Literal {
            key: artifact_key.to_string(),
            value: crate::session::artifacts::CONTAINER_ARTIFACT_DIR.to_string(),
        });
    }

    let mut docker_args: Vec<String> = vec![
        "exec".into(),
        "-i".into(),
        "-w".into(),
        container_workdir.to_string(),
    ];

    // The request's auth payload (`provider_env`) is claimed ahead of the
    // per-adapter allowlist (#3238), mirroring the non-sandboxed paths where
    // `provider_env` is applied last and so wins a shared key. Denied keys and
    // host-only paths (which name nothing inside the container) never cross.
    // Every forwarded value targets the container, never the host's runtime client.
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
            env_entries.push(EnvEntry::Inherit { key, value });
        } else {
            tracing::warn!(
                target: "acp",
                key = %key,
                reason = "names a host path and nothing inside the container",
                "dropping host-only path variable from a sandboxed launch"
            );
        }
    }

    // These trusted adapter overrides used to ride ACP_AGENT_ENV. In a sandbox
    // they must target the container, not the runtime process. Preserve their
    // last-wins order: operator environment, provider selection, then minted MCP.
    for (key, value) in config
        .host_environment
        .iter()
        .chain(&config.provider_routing)
    {
        if let Some(reason) = host_environment_denyreason(key) {
            tracing::warn!(
                target: "acp",
                key = %key,
                reason,
                "rejecting configured host environment key",
            );
            continue;
        }
        env_entries.push(EnvEntry::Inherit {
            key: key.clone(),
            value: value.clone(),
        });
    }
    env_entries.extend((&config.mcp_credentials).into_iter().map(|(key, value)| {
        EnvEntry::Literal {
            key: key.clone(),
            value: value.clone(),
        }
    }));
    // `-e` overrides the env-file, so keep the winning entry and its source first.
    let mut settled = std::collections::HashSet::new();
    env_entries.reverse();
    env_entries.retain(|entry| settled.insert(entry.key().to_string()));
    env_entries.reverse();
    for entry in &mut env_entries {
        if let EnvEntry::Inherit { key, value } = entry {
            if (container_env_file_entry_fits(key, value) && !value.contains(['\n', '\r']))
                || value.contains('\0')
                || !may_set_on_runtime_client(key)
            {
                *entry = EnvEntry::Literal {
                    key: std::mem::take(key),
                    value: std::mem::take(value),
                };
            }
        }
    }
    let environment = docker_env_args(&env_entries);
    docker_args.extend(environment.argv);
    let target_env = TargetEnvFile::create(&environment.target_env)
        .map_err(|error| AcpError::Spawn(error.to_string()))?;

    docker_args.push(
        sandbox
            .container_id
            .as_ref()
            .unwrap_or(&sandbox.container_name)
            .clone(),
    );
    let exec_prefix_len = docker_args.len();
    docker_args.push(config.spec.command.clone());
    for a in &config.spec.args {
        docker_args.push(a.clone());
    }

    Ok(SandboxArgv {
        docker_binary,
        docker_args,
        exec_prefix_len,
        client_env: environment.inherit,
        target_env,
    })
}

/// Whether a container value may pass through the runtime client's own environment: not a
/// variable the client, its loader or the runner reads.
fn may_set_on_runtime_client(key: &str) -> bool {
    use crate::process::prime::{AGENT_DIR_ENV, RUNTIME_TEMP_DIR_ENV};
    use crate::session::environment::{host_env_key_inherited, HOST_BASE_ENV_KEYS};

    let key_os = std::ffi::OsStr::new(key);
    provider_env_denyreason(key).is_none()
        && host_environment_denyreason(key).is_none()
        && host_env_key_inherited(key_os, true)
        && !host_env_key_inherited(key_os, false)
        && !HOST_BASE_ENV_KEYS.contains(&key)
        && key != crate::process::systemd::INJECTED_VAR
        // The Prime probe parses the agent directory as a line; Prime sets TMPDIR on launch.
        && !matches!(key, AGENT_DIR_ENV | RUNTIME_TEMP_DIR_ENV)
        && !crate::containers::is_runtime_client_key(key)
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

    /// Read only the protected descriptor, with no inherited process environment.
    fn env_file_contents(argv: &SandboxArgv) -> String {
        let mut reader = std::process::Command::new("/bin/cat");
        reader.env_clear().arg("/dev/fd/9");
        argv.target_env
            .as_ref()
            .expect("env-file attached")
            .attach(&mut reader)
            .unwrap();
        let output = reader.output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    }

    /// The effective value is read back through the descriptor a real launch inherits.
    fn assert_delivered_by_env_file(argv: &SandboxArgv, key: &str, value: &str) {
        let env_file = argv
            .docker_args
            .iter()
            .position(|a| a == "--env-file")
            .expect("env-file named in argv");
        assert_eq!(argv.docker_args[env_file + 1], "/dev/fd/9");
        assert!(env_file + 1 < argv.exec_prefix_len);
        assert!(!argv.docker_args.iter().any(|a| a.contains(key)), "{key}");
        let output = env_file_contents(argv);
        assert_eq!(
            output.lines().rev().find_map(|line| {
                let (name, value) = line.split_once('=')?;
                (name == key).then_some(value)
            }),
            Some(value),
            "{key}"
        );
    }

    fn assert_absent(argv: &SandboxArgv, key: &str) {
        assert!(
            !argv.docker_args.iter().any(|a| a == key)
                && !argv
                    .docker_args
                    .iter()
                    .any(|a| a.starts_with(&format!("{key}=")))
                && !env_file_contents(argv)
                    .lines()
                    .any(|line| line.split_once('=').is_some_and(|(name, _)| name == key)),
            "{key} must not cross the container boundary, got {:?}",
            argv.docker_args
        );
    }

    /// Minted MCP credentials cross only through the protected container env-file,
    /// never in the runtime environment or the `docker exec` argv.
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
            assert_delivered_by_env_file(&argv, key, value);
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
        assert_delivered_by_env_file(&argv, "OPENAI_API_KEY", "sk-openai");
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

        assert_delivered_by_env_file(&argv, "ZZ_TOKEN", "tok");
        assert_delivered_by_env_file(&argv, "ZZ_REGION", "eu");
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

        let contents = env_file_contents(&argv);
        let values: Vec<&str> = contents
            .lines()
            .filter_map(|line| line.strip_prefix("ANTHROPIC_API_KEY="))
            .collect();
        assert_eq!(
            values,
            vec!["sk-session-request"],
            "the request credential must win and be forwarded exactly once"
        );
        // Never as `-e KEY=VALUE`, which would leak the secret into argv.
        assert_delivered_by_env_file(&argv, "ANTHROPIC_API_KEY", "sk-session-request");
    }

    /// Precedence across every source, none of them touching the engine client.
    #[test]
    #[serial_test::serial]
    fn build_sandbox_docker_argv_keeps_all_target_sources_in_the_env_file() {
        let home = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("DOCKER_HOST", "allowlist"),
            ("FAKE_REQUEST", "allowlist"),
        ]);
        let mut info = sandbox("aoe-sandbox-fake-custody", Some("/workspace/fake"));
        info.extra_env = Some(vec!["FAKE_CONFIG=config".into(), "FAKE_EMPTY=".into()]);
        let mut config = sandbox_config(home.path(), &info);
        config.spec.env_allowlist = Some(vec!["DOCKER_HOST".into(), "FAKE_REQUEST".into()]);
        let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        config.provider_env = pairs(&[
            ("FAKE_CONFIG", "request"),
            ("FAKE_EMPTY", "request"),
            ("FAKE_REQUEST", "request"),
            ("FAKE_OPERATOR", "request"),
            ("FAKE_MINTED", "request"),
        ]);
        config.host_environment = pairs(&[
            ("FAKE_OPERATOR", "operator"),
            ("FAKE_MINTED", "operator"),
            ("CLAUDE_CODE_USE_BEDROCK", "operator"),
        ]);
        config.provider_routing =
            crate::session::environment::provider_override_env("bedrock").unwrap();
        config.mcp_credentials = pairs(&[("FAKE_MINTED", "minted")]).into();

        let argv = build_sandbox_docker_argv(&config, &info, "/workspace/fake").unwrap();
        for (key, value) in [
            ("DOCKER_HOST", "allowlist"),
            ("FAKE_CONFIG", "config"),
            ("FAKE_EMPTY", ""),
            ("FAKE_REQUEST", "request"),
            ("FAKE_OPERATOR", "operator"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("FAKE_MINTED", "minted"),
        ] {
            assert_delivered_by_env_file(&argv, key, value);
        }
        assert!(argv.client_env.is_empty());
        assert!(!argv.docker_args.iter().any(|arg| arg == "-e"));
    }

    #[test]
    #[serial_test::serial]
    fn build_sandbox_docker_argv_delivers_provider_looking_keys_verbatim() {
        let home = crate::session::test_support::isolate_app_dir();
        let mut info = sandbox("aoe-sandbox-fake-provider", Some("/workspace/fake"));
        info.provider = Some("api".into());
        let mut config = sandbox_config(home.path(), &info);
        config.spec.env_allowlist = Some(Vec::new());
        config.provider_env = [
            "DOCKER_HOST",
            "DOCKER_CONTEXT",
            "DOCKER_CONFIG",
            "DOCKER_CUSTOM_HEADERS",
            "CONTAINER_HOST",
            "PODMAN_CONNECTIONS_CONF",
            "SSL_CERT_FILE",
            "HTTP_PROXY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            crate::process::runner::ACP_AGENT_ENV,
        ]
        .map(|key| {
            (
                key.to_string(),
                format!("FAKE_{key}_VALUE=with spaces and ünicode"),
            )
        })
        .into();
        let argv = build_sandbox_docker_argv(&config, &info, "/workspace/fake").unwrap();
        for (key, value) in &config.provider_env {
            assert_delivered_by_env_file(&argv, key, value);
            assert!(!argv
                .docker_args
                .iter()
                .any(|arg| arg.contains(value.as_str())));
        }
    }

    /// An env-file cannot hold a line break, so such a value goes as `-e KEY`.
    #[test]
    #[serial_test::serial]
    fn build_sandbox_docker_argv_forwards_multiline_values_by_name() {
        const PEM: &str = "FAKE_BEGIN\r\nFAKE_BODY\n";
        let home = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::set(&[("FAKE_NAMED", PEM)]);
        let mut info = sandbox("aoe-sandbox-fake-multiline", Some("/workspace/fake"));
        info.extra_env = Some(vec!["FAKE_NAMED".into(), "FAKE_LITERAL=shadowed".into()]);
        info.before_start_env = vec![("FAKE_HOOK".into(), PEM.into())];
        let mut config = sandbox_config(home.path(), &info);
        config.spec.env_allowlist = Some(Vec::new());
        config.provider_env = vec![
            ("FAKE_REQUEST".into(), PEM.into()),
            ("FAKE_OVERRIDDEN".into(), PEM.into()),
        ];
        config.host_environment = vec![
            ("FAKE_OVERRIDDEN".into(), "operator".into()),
            ("FAKE_LITERAL".into(), PEM.into()),
        ];

        let argv = build_sandbox_docker_argv(&config, &info, "/workspace/fake").unwrap();
        let prefix = &argv.docker_args[..argv.exec_prefix_len];
        for key in ["FAKE_NAMED", "FAKE_HOOK", "FAKE_REQUEST", "FAKE_LITERAL"] {
            assert!(prefix.windows(2).any(|a| a == ["-e", key]), "{key}");
            assert!(argv.client_env.contains(&(key.into(), PEM.into())), "{key}");
        }
        assert_eq!(argv.client_env.len(), 4);
        assert!(!env_file_contents(&argv).contains("FAKE_LITERAL="));
        assert!(!argv.docker_args.iter().any(|a| a.contains("FAKE_BODY")));
        assert!(!env_file_contents(&argv).contains("FAKE_BODY"));
        assert_delivered_by_env_file(&argv, "FAKE_OVERRIDDEN", "operator");
    }

    #[test]
    #[serial_test::serial]
    fn build_sandbox_docker_argv_forwards_oversized_inherited_values_by_name() {
        let home = crate::session::test_support::isolate_app_dir();
        let info = sandbox("aoe-sandbox-fake-large", Some("/workspace/fake"));
        let mut config = sandbox_config(home.path(), &info);
        config.spec.env_allowlist = Some(Vec::new());
        let key = "FAKE_LARGE";
        for line_bytes in [65_535, 65_536, 65_537, 70 * 1024 + key.len() + 2] {
            let mut value = "FAKE".repeat(line_bytes / 4);
            value.truncate(line_bytes - key.len() - 2);
            config.provider_env = vec![(key.into(), value.clone())];
            let argv = build_sandbox_docker_argv(&config, &info, "/workspace/fake").unwrap();
            let contents = env_file_contents(&argv);
            if line_bytes <= 65_536 {
                assert!(argv.client_env.is_empty());
                assert!(!argv.docker_args.iter().any(|arg| arg == "-e"));
                assert!(contents
                    .lines()
                    .any(|line| line.split_once('=') == Some((key, value.as_str()))));
            } else {
                assert!(argv.docker_args[..argv.exec_prefix_len]
                    .windows(2)
                    .any(|args| args == ["-e", key]));
                assert_eq!(argv.client_env.len(), 1);
                assert!(argv.client_env[0].0 == key && argv.client_env[0].1 == value);
                assert!(!contents.contains(key));
            }
            assert!(!argv.docker_args.iter().any(|arg| arg.contains(&value)));
        }
    }

    #[test]
    #[serial_test::serial]
    fn build_sandbox_docker_argv_refuses_oversized_protected_values_without_echoing_them() {
        let home = crate::session::test_support::isolate_app_dir();
        let large = "FAKE".repeat(70 * 1024 / 4);
        for ambient_present in [false, true] {
            let mut ambient =
                crate::session::test_support::EnvGuard::unset(&["DOCKER_HOST", "DOCKER_CONTEXT"]);
            if ambient_present {
                ambient = ambient
                    .and_set("DOCKER_HOST", "FAKE_AMBIENT")
                    .and_set("DOCKER_CONTEXT", "FAKE_AMBIENT");
            }
            let _ambient = ambient;
            for key in [
                "DOCKER_HOST",
                "DOCKER_CONTEXT",
                crate::process::prime::AGENT_DIR_ENV,
                crate::process::prime::RUNTIME_TEMP_DIR_ENV,
                crate::process::runner::ACP_AGENT_ENV,
                crate::process::systemd::INJECTED_VAR,
                "LD_PRELOAD",
                "FAKE_LITERAL",
                "FAKE_MINTED",
                "FAKE_NUL",
                "INVALID-KEY",
            ] {
                let mut info = sandbox("aoe-sandbox-fake-large-refusal", Some("/workspace/fake"));
                let value = if key == "FAKE_NUL" {
                    "FAKE_SECRET\0FAKE_SUFFIX"
                } else {
                    large.as_str()
                };
                if key == "FAKE_LITERAL" {
                    info.extra_env = Some(vec![format!("{key}={value}")]);
                } else if key != "FAKE_MINTED" && key != "INVALID-KEY" {
                    info.before_start_env = vec![(key.into(), value.into())];
                }
                let mut config = sandbox_config(home.path(), &info);
                config.spec.env_allowlist = Some(Vec::new());
                if key == "FAKE_MINTED" {
                    config.mcp_credentials = vec![(key.into(), value.into())].into();
                } else if key == "INVALID-KEY" {
                    config.provider_env = vec![(key.into(), value.into())];
                }
                let error = match build_sandbox_docker_argv(&config, &info, "/workspace/fake") {
                    Ok(_) => panic!("{key} must refuse the launch"),
                    Err(error) => error.to_string(),
                };
                assert!(error.contains(key), "refusal must identify its key");
                assert!(!error.contains(value));
                assert!(!error.contains("FAKE_SECRET") && !error.contains("FAKE_SUFFIX"));
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn build_sandbox_docker_argv_refuses_unrepresentable_values_without_echoing_them() {
        let home = crate::session::test_support::isolate_app_dir();
        const PEM: &str = "FAKE_SECRET\nFAKE_SUFFIX";
        // Keys the client, its loader or the runner reads, then a NUL.
        let hook_values = [
            ("DOCKER_HOST", PEM),
            ("DOCKER_CUSTOM_HEADERS", PEM),
            ("http_proxy", PEM),
            ("Http_Proxy", PEM),
            ("Container_Proxy", PEM),
            (crate::process::prime::AGENT_DIR_ENV, PEM),
            (crate::process::prime::RUNTIME_TEMP_DIR_ENV, PEM),
            ("LD_PRELOAD", PEM),
            (crate::process::runner::ACP_AGENT_ENV, PEM),
            (crate::process::systemd::INJECTED_VAR, PEM),
            ("FAKE_NUL", "FAKE_SECRET\0FAKE_SUFFIX"),
        ];
        let cases = hook_values
            .map(|(key, value)| (key, vec![(key.to_string(), value.to_string())], Vec::new()))
            .into_iter()
            .chain([(
                "FAKE_LITERAL",
                Vec::new(),
                vec![format!("FAKE_LITERAL={PEM}")],
            )]);
        for (key, before_start, extra_env) in cases {
            let mut info = sandbox("aoe-sandbox-fake-invalid", Some("/workspace/fake"));
            info.before_start_env = before_start;
            info.extra_env = Some(extra_env);
            let mut config = sandbox_config(home.path(), &info);
            config.spec.env_allowlist = Some(Vec::new());
            let error = match build_sandbox_docker_argv(&config, &info, "/workspace/fake") {
                Ok(_) => panic!("{key} must refuse the launch"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains(key), "{key}: {error}");
            assert!(!error.contains("FAKE_SECRET") && !error.contains("FAKE_SUFFIX"));
        }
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
        assert_delivered_by_env_file(&argv, "ANTHROPIC_API_KEY", "sk-request");
    }
}
