//! The container a sandboxed session runs in, and the `docker exec` argv the
//! agent command is wrapped in.

use crate::acp::fs_handler::SandboxPathMap;
use crate::containers::container_interface::{InspectedContainer, VolumeMount};
use crate::containers::{ContainerRuntime, RuntimeExecutionSnapshot};
use crate::session::capture::store::{declared_store, DirId};
use crate::session::fork_staging::ForkStagingCheck;
use crate::session::{AnchoredDir, SandboxInfo, WorkspaceInfo};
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
    /// Host store only after a live visibility proof.
    pub(super) conversation_store: Option<PathBuf>,
    /// Both strong identities observed together before exec.
    pub(super) attested_roots: Option<(DirId, DirId)>,
    pub(super) store_binding: Option<SandboxStoreBinding>,
    pub(super) docker_binary: String,
    pub(super) docker_args: Vec<String>,
    pub(super) exec_prefix_len: usize,
    pub(super) inherit_env: Vec<(String, String)>,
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
    build_sandbox_docker_argv_with_runtime(
        config,
        sandbox,
        container_workdir,
        crate::containers::get_container_runtime(),
    )
}

fn build_sandbox_docker_argv_with_runtime(
    config: &SpawnConfig,
    sandbox: &SandboxInfo,
    container_workdir: &str,
    runtime: ContainerRuntime,
) -> Result<SandboxArgv, AcpError> {
    use crate::containers::container_interface::{docker_env_args, EnvEntry, TargetEnvFile};
    let mut docker_binary = runtime.base.binary.to_string();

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
    let config_dir_env =
        declared_store(&config.store_agent).map(|store| store.config_dir_env.as_str());
    // Sandbox HOME must not become the client HOME. The declared config route
    // is guest data too, even if its key is also meaningful to the client.
    for entry in &mut env_entries {
        if let EnvEntry::Inherit { key, value } = entry {
            if key == "HOME" || Some(key.as_str()) == config_dir_env {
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

    let selected = sandbox
        .container_id
        .as_ref()
        .unwrap_or(&sandbox.container_name);
    let (store_binding, attested_roots) = SandboxStoreBinding::for_launch(
        config,
        &runtime,
        selected,
        sandbox.container_id.is_some(),
        &environment.target_env,
        &inherit_env,
    )
    .map_or((None, None), |(binding, roots)| (Some(binding), roots));
    let conversation_store = attested_roots
        .as_ref()
        .map(|(store, _)| store.path().to_path_buf());
    if config.fork_from.is_some() && store_binding.is_none() {
        return Err(AcpError::ForkRefused(
            crate::session::fork_staging::REFUSAL_MESSAGE.into(),
        ));
    }
    if let Some(binding) = &store_binding {
        docker_binary = binding.runtime.program.to_string_lossy().into_owned();
        docker_args.splice(0..0, binding.runtime.global_arguments.iter().cloned());
    }
    docker_args.push(
        store_binding
            .as_ref()
            .map_or_else(|| selected.clone(), |binding| binding.container_id.clone()),
    );
    let exec_prefix_len = docker_args.len();
    docker_args.push(config.spec.command.clone());
    for a in &config.spec.args {
        docker_args.push(a.clone());
    }

    Ok(SandboxArgv {
        conversation_store,
        attested_roots,
        store_binding,
        docker_binary,
        docker_args,
        exec_prefix_len,
        inherit_env,
        target_env,
    })
}

/// Which guest store keys the launch explicitly sets to paths equal to the
/// managed defaults. The others must still come from the inspected container at use.
#[derive(Debug, Clone, Copy, Default)]
struct GuestStoreRoute {
    home_overridden: bool,
    config_overridden: bool,
}

impl GuestStoreRoute {
    fn allows(self, inspected: &[String], key: &str, expected: &str, home: bool) -> bool {
        let mut entries = inspected.iter().filter(|entry| {
            entry
                .split_once('=')
                .map_or(entry.as_str(), |(name, _)| name)
                == key
        });
        let first = entries.next();
        if entries.next().is_some() || first.is_some_and(|entry| entry == key) {
            return false;
        }
        let overridden = if home {
            self.home_overridden
        } else {
            self.config_overridden
        };
        overridden
            || first.map_or(!home, |entry| {
                entry
                    .split_once('=')
                    .is_some_and(|(_, value)| Path::new(value) == Path::new(expected))
            })
    }
}

/// The exact runtime, immutable container, guest route and host identity selected for exec.
#[derive(Debug, Clone)]
pub(super) struct SandboxStoreBinding {
    pub(super) runtime: RuntimeExecutionSnapshot,
    container_id: String,
    store_agent: String,
    route: GuestStoreRoute,
    store: DirId,
    transcript_root: Option<DirId>,
}

/// Strong identities of the store and transcript root, observed in one proof.
type StoreRoots = (DirId, DirId);

// Eligibility only permits inspection; the mount mapping and live nonce establish visibility.
fn store_proof_candidate(runtime: &RuntimeExecutionSnapshot) -> bool {
    use crate::session::ContainerRuntimeName;
    match runtime.kind {
        ContainerRuntimeName::Docker | ContainerRuntimeName::Podman => {
            runtime
                .endpoint
                .strip_prefix("unix://")
                .is_some_and(|socket| Path::new(socket).is_absolute())
                || (runtime.kind == ContainerRuntimeName::Podman
                    && runtime.local_mounts
                    && runtime.endpoint == "local://podman")
        }
        ContainerRuntimeName::AppleContainer => {
            runtime.local_mounts && runtime.endpoint == "local://apple-container"
        }
    }
}

impl SandboxStoreBinding {
    fn for_launch(
        config: &SpawnConfig,
        runtime: &ContainerRuntime,
        selected: &str,
        selected_by_id: bool,
        target_env: &[(String, String)],
        inherit_env: &[(String, String)],
    ) -> Option<(Self, Option<StoreRoots>)> {
        // These launch paths can replace the exec we inspected.
        if config.proxy.is_some() || config.uses_native_prime() {
            return None;
        }
        let declared = declared_store(&config.store_agent)?;
        let layout = declared.transcript_layout()?;
        let home = crate::session::config::container_config::CONTAINER_HOME;
        let guest_store = Path::new(home).join(&declared.default_dir);
        let carrier = || {
            config
                .provider_routing
                .iter()
                .rev()
                .chain(config.host_environment.iter().rev())
                .filter(|(key, _)| super::spawn::host_environment_denyreason(key).is_none())
        };
        let routing_overrides: Vec<_> =
            carrier().chain(inherit_env.iter().rev()).cloned().collect();
        let execution =
            RuntimeExecutionSnapshot::capture_with_cwd(runtime, &routing_overrides, &config.cwd)
                .ok()?;
        if !store_proof_candidate(&execution) {
            return None;
        }
        // A carrier value alone isn't an exec override. For an actual `-e KEY`,
        // model the runner's frozen runtime first, then its surviving carrier,
        // then the runner's inherited value. Explicit -e wins over --env-file.
        let guest_override = |name: &str, expected: &str| {
            let target = target_env
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str());
            let value = if let Some((_, inherited)) =
                inherit_env.iter().rev().find(|(key, _)| key == name)
            {
                // Do not assume Docker/Podman precedence for a double-set
                // route on Apple's exec implementation.
                if target.is_some()
                    && execution.kind == crate::session::ContainerRuntimeName::AppleContainer
                {
                    return None;
                }
                Some(
                    match execution.routing.iter().find(|(key, _)| key == name) {
                        Some((_, value)) => value.as_deref()?,
                        None => carrier()
                            .find(|(key, _)| key == name)
                            .map_or(inherited.as_str(), |(_, value)| value.as_str()),
                    },
                )
            } else {
                target
            };
            // Match managed container validation's Path equality, not host canonicalization.
            match value {
                Some(value) if Path::new(value) != Path::new(expected) => None,
                _ => Some(value.is_some()),
            }
        };
        let route = GuestStoreRoute {
            home_overridden: guest_override("HOME", home)?,
            config_overridden: guest_override(&declared.config_dir_env, guest_store.to_str()?)?,
        };
        let (inspected, environment) = runtime
            .inspect_container_for_store(selected, &execution)
            .ok()?;
        if inspected.id.is_empty() || (selected_by_id && inspected.id != selected) {
            return None;
        }
        let path = Self::mapped_store(&config.store_agent, route, &inspected, &environment)?;
        let store = AnchoredDir::open(&path).ok()?;
        let store_id = DirId::from_anchor(&store).ok()?;
        let relative = Path::new(layout.directory);
        let forking = config.fork_from.is_some();
        let planned = || config.sandbox_store.as_ref()?.canonicalize().ok();
        if forking && planned().as_deref() != Some(path.as_path()) {
            return None;
        }
        let root = match store.child(relative) {
            Ok(root) => Some(root),
            Err(error)
                if !forking
                    && error.downcast_ref::<nix::errno::Errno>()
                        == Some(&nix::errno::Errno::ENOENT) =>
            {
                // Initialize only the current managed directory, not an old
                // store found in a reused container. Never follow links below it.
                if planned().as_deref() == Some(path.as_path()) && store.require_current().is_ok() {
                    store.create_child(relative).ok()
                } else {
                    None
                }
            }
            Err(_) => return None,
        };
        let transcript_root = match &root {
            Some(root) => Some(DirId::from_anchor(root).ok()?),
            None => None,
        };
        let binding = Self {
            runtime: execution,
            container_id: inspected.id,
            store_agent: config.store_agent.clone(),
            route,
            store: store_id,
            transcript_root,
        };
        let roots = if forking {
            let staging = config.fork_staging.as_ref()?;
            Some(
                binding
                    .prove_visible_transcripts(&store, root.as_ref()?, Some(staging))
                    .ok()?,
            )
        } else if root.is_some() {
            Some(binding.attest_source()?)
        } else {
            // The route is pinned, but no transcript root was observed for this launch.
            None
        };
        Some((binding, roots))
    }

    /// Re-inspect the launch transport/container and prove the directory pair
    /// visible there. A missing root is not created by this observation.
    fn attest_source(&self) -> Option<StoreRoots> {
        self.recheck(None).ok()
    }

    pub(super) fn verify(&self, staging: &ForkStagingCheck) -> anyhow::Result<PathBuf> {
        self.recheck(Some(staging))
            .map(|(store, _)| store.path().to_path_buf())
    }

    fn recheck(&self, staging: Option<&ForkStagingCheck>) -> anyhow::Result<StoreRoots> {
        anyhow::ensure!(
            store_proof_candidate(&self.runtime),
            "sandbox runtime cannot prove local store visibility"
        );
        let runtime = match self.runtime.kind {
            crate::session::ContainerRuntimeName::Docker => {
                crate::containers::ContainerRuntime::docker()
            }
            crate::session::ContainerRuntimeName::Podman => {
                crate::containers::ContainerRuntime::podman()
            }
            crate::session::ContainerRuntimeName::AppleContainer => {
                crate::containers::ContainerRuntime::apple_container()
            }
        };
        let (inspected, environment) =
            runtime.inspect_container_for_store(&self.container_id, &self.runtime)?;
        anyhow::ensure!(
            inspected.id == self.container_id,
            "sandbox container changed"
        );
        let path = Self::mapped_store(&self.store_agent, self.route, &inspected, &environment)
            .context("sandbox conversation store is not visible to this worker")?;
        let layout = crate::session::capture::store::transcript_layout(&self.store_agent)
            .context("sandbox transcript layout is unavailable")?;
        let store = AnchoredDir::open(&path)?;
        let root = store.child(Path::new(layout.directory))?;
        self.prove_visible_transcripts(&store, &root, staging)
    }

    fn prove_visible_transcripts(
        &self,
        store: &AnchoredDir,
        root: &AnchoredDir,
        staging: Option<&ForkStagingCheck>,
    ) -> anyhow::Result<StoreRoots> {
        use std::io::Write as _;
        let declared = declared_store(&self.store_agent)
            .context("sandbox store declaration is unavailable")?;
        let layout = declared
            .transcript_layout()
            .context("sandbox transcript layout is unavailable")?;
        let check_identities = || -> anyhow::Result<StoreRoots> {
            let store_id = DirId::from_anchor(store)?;
            let root_id = DirId::from_anchor(root)?;
            anyhow::ensure!(store_id == self.store, "sandbox store identity changed");
            anyhow::ensure!(
                self.transcript_root
                    .as_ref()
                    .is_none_or(|pinned| pinned == &root_id)
                    && root_id.path() == store_id.path().join(layout.directory),
                "sandbox transcript root identity changed"
            );
            Ok((store_id, root_id))
        };
        check_identities()?;
        if let Some(staging) = staging {
            staging.verify_transcript_root(root)?;
        }
        let relative = PathBuf::from(format!(
            ".aoe-store-proof-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut file = root
            .create_new_regular(&relative)?
            .context("sandbox store challenge already exists")?;
        let proof = uuid::Uuid::new_v4().simple().to_string();
        let result = (|| -> anyhow::Result<()> {
            file.write_all(proof.as_bytes())?;
            let container_path =
                Path::new(crate::session::config::container_config::CONTAINER_HOME)
                    .join(&declared.default_dir)
                    .join(layout.directory)
                    .join(&relative);
            let output = self.runtime.exec_output(
                &self.container_id,
                &[
                    "/bin/sh".into(),
                    "-c".into(),
                    "head -c 64 \"$1\"".into(),
                    "aoe-store-proof".into(),
                    container_path
                        .to_str()
                        .context("sandbox store path is not UTF-8")?
                        .into(),
                ],
                std::time::Duration::from_secs(5),
            )?;
            root.require_current_file(&relative, &file)?;
            anyhow::ensure!(
                output.status.success() && output.stdout == proof.as_bytes(),
                "sandbox worker cannot see the transcript directory"
            );
            Ok(())
        })();
        let cleanup = cleanup_store_proof(root, &relative, &file);
        result?;
        cleanup?;
        check_identities()
    }

    fn mapped_store(
        store_agent: &str,
        route: GuestStoreRoute,
        inspected: &InspectedContainer,
        environment: &[String],
    ) -> Option<PathBuf> {
        use crate::containers::container_interface::host_path_for_mounts;
        if !inspected.running {
            return None;
        }
        let declared = declared_store(store_agent)?;
        let home = crate::session::config::container_config::CONTAINER_HOME;
        let store = Path::new(home).join(&declared.default_dir);
        if !route.allows(environment, "HOME", home, true)
            || !route.allows(
                environment,
                &declared.config_dir_env,
                store.to_str()?,
                false,
            )
        {
            return None;
        }
        let transcripts = store.join(declared.transcript_layout()?.directory);
        let shadow = || {
            inspected
                .ordinary_mounts
                .iter()
                .chain(&inspected.opaque_mounts)
                .map(|mount| mount.container_path.to_str())
                .collect::<Option<Vec<_>>>()
        };
        let shadow = shadow()?;
        // A descendant mount can hide one receipt file even when the directory itself maps.
        if inspected
            .bind_mounts
            .iter()
            .map(|mount| Path::new(&mount.container_path))
            .chain(shadow.iter().map(|target| Path::new(*target)))
            .any(|target| target != transcripts && target.starts_with(&transcripts))
        {
            return None;
        }
        let mapped =
            host_path_for_mounts(&inspected.bind_mounts, shadow.iter().copied(), &store, true)?;
        let mapped_transcripts = host_path_for_mounts(
            &inspected.bind_mounts,
            shadow.iter().copied(),
            &transcripts,
            true,
        )?;
        let resolved = mapped.canonicalize().ok()?;
        let relative = declared.transcript_layout()?.directory;
        // A missing transcript root can be deferred only if the two lexical
        // mount mappings already agree. An existing alias needs canonical proof.
        if mapped_transcripts != mapped.join(relative)
            && mapped_transcripts.canonicalize().ok()? != resolved.join(relative)
        {
            return None;
        }
        Some(resolved)
    }
}

fn cleanup_store_proof(
    root: &crate::session::AnchoredDir,
    relative: &Path,
    file: &std::fs::File,
) -> anyhow::Result<()> {
    let private = PathBuf::from(format!(
        ".aoe-store-proof-custody-{}",
        uuid::Uuid::new_v4().simple()
    ));
    nix::sys::stat::mkdirat(
        root.descriptor(),
        private.as_path(),
        nix::sys::stat::Mode::S_IRWXU,
    )
    .context("reserving private sandbox proof custody")?;
    let custody = root.child(&private)?;
    custody.check_owner_only()?;
    let leaf = Path::new("proof");
    #[cfg(test)]
    STORE_PROOF_CLEANUP_HOOK.with(|hook| {
        let hook = hook.borrow_mut().take();
        if let Some(hook) = hook {
            hook(root, relative);
        }
    });
    if let Err(error) = root.rename_into_private_dir(relative, &custody, leaf.as_os_str()) {
        root.remove_empty_child(&private, &custody)?;
        return Err(error);
    }
    if let Err(error) = custody.require_current_file(leaf, file) {
        match custody.rename_child_exclusive(leaf, root, relative) {
            Ok(()) => root.remove_empty_child(&private, &custody)?,
            Err(restore_error) => {
                tracing::warn!(target: "acp.protocol.spawn", path = %custody.path().display(),
                    error = %restore_error, "preserved a replaced sandbox proof file in private custody");
            }
        }
        return Err(error).context("sandbox proof file was replaced before cleanup");
    }
    custody.remove_file(leaf)?;
    root.remove_empty_child(&private, &custody)
}

#[cfg(test)]
type StoreProofCleanupHook = Box<dyn FnOnce(&crate::session::AnchoredDir, &Path)>;
#[cfg(test)]
thread_local! {
    static STORE_PROOF_CLEANUP_HOOK: std::cell::RefCell<Option<StoreProofCleanupHook>> = const { std::cell::RefCell::new(None) };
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
pub(super) struct StoreRuntimeFixture {
    pub(super) root: tempfile::TempDir,
    pub(super) binding: SandboxStoreBinding,
    pub(super) actual: PathBuf,
    pub(super) staging: crate::session::fork_staging::ForkStagingCheck,
    _stage: Box<dyn std::any::Any>,
}

#[cfg(test)]
impl StoreRuntimeFixture {
    pub(super) fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let (stage, staging, actual) = crate::session::fork_staging::staged_fixture();
        std::fs::write(
            root.path().join("visible-directory"),
            actual.join("projects").to_str().unwrap(),
        )
        .unwrap();
        let program = root.path().join("docker");
        let script = format!(
            "#!/bin/sh\nroot={}\n[ \"$DOCKER_HOST\" = unix:///var/run/docker.sock ] || exit 41\ncase \"$*\" in\n'container inspect selected-id'|'inspect selected-id') /bin/cat \"$root/container.json\";;\n'volume inspect store-volume') /bin/cat \"$root/volume.json\";;\nexec\\ *)\n  case \" $* \" in *' selected-id '*) ;; *) exit 42;; esac\n  for path do :; done\n  case \"$path\" in /root/.claude/projects/.aoe-store-proof-*) ;; *) exit 42;; esac\n  visible=$(/bin/cat \"$root/visible-directory\")\n  /usr/bin/head -c 64 \"$visible/${{path##*/}}\";;\n*) exit 42;;\nesac\n",
            crate::session::environment::shell_escape(&root.path().to_string_lossy()),
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            root.path().join("volume.json"),
            serde_json::json!([{
                "Driver": "local", "Options": {"type": "none", "o": "bind", "device": actual}
            }])
            .to_string(),
        )
        .unwrap();
        let binding = SandboxStoreBinding {
            runtime: crate::containers::RuntimeExecutionSnapshot {
                kind: crate::session::ContainerRuntimeName::Docker,
                program,
                cwd: root.path().to_owned(),
                endpoint: "unix:///var/run/docker.sock".into(),
                local_mounts: true,
                routing: vec![(
                    "DOCKER_HOST".into(),
                    Some("unix:///var/run/docker.sock".into()),
                )],
                global_arguments: Vec::new(),
            },
            container_id: "selected-id".into(),
            store_agent: "claude".into(),
            route: GuestStoreRoute::default(),
            store: DirId::from_anchor(&AnchoredDir::open(&actual.canonicalize().unwrap()).unwrap())
                .unwrap(),
            transcript_root: Some(
                DirId::from_anchor(&AnchoredDir::open(&actual.join("projects")).unwrap()).unwrap(),
            ),
        };
        let fixture = Self {
            root,
            binding,
            actual,
            staging,
            _stage: Box::new(stage),
        };
        fixture.set_mounts(vec![], vec!["HOME=/root"]);
        fixture
    }

    fn use_endpoint(&mut self, kind: crate::session::ContainerRuntimeName, endpoint: &str) {
        use std::os::unix::fs::PermissionsExt;
        let original = self.root.path().join("docker-original");
        std::fs::rename(&self.binding.runtime.program, &original).unwrap();
        let binary = match kind {
            crate::session::ContainerRuntimeName::Docker => "docker",
            crate::session::ContainerRuntimeName::Podman => "podman",
            crate::session::ContainerRuntimeName::AppleContainer => unreachable!(),
        };
        let program = self.root.path().join(binary);
        std::fs::write(&program, format!(
            "#!/bin/sh\n[ \"${{CONTAINER_HOST:-$DOCKER_HOST}}\" = {} ] || exit 44\ncase \"$1\" in\ninfo) echo true; exit;;\nsystem) echo '[]'; exit;;\ncontext) echo '{{\"Name\":\"default\",\"Endpoints\":{{\"docker\":{{\"Host\":\"\"}}}}}}'; exit;;\nesac\nprintf '%s\\n' \"$*\" >> {}\nDOCKER_HOST=unix:///var/run/docker.sock exec {} \"$@\"\n",
            crate::session::environment::shell_escape(endpoint),
            crate::session::environment::shell_escape(&self.root.path().join("store-calls").to_string_lossy()),
            crate::session::environment::shell_escape(&original.to_string_lossy()),
        )).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        self.binding.runtime.kind = kind;
        self.binding.runtime.program = program;
        self.binding.runtime.endpoint = endpoint.into();
        self.binding.runtime.local_mounts = false;
        self.binding.runtime.routing = vec![
            ("DOCKER_HOST".into(), Some(endpoint.into())),
            ("CONTAINER_HOST".into(), Some(endpoint.into())),
        ];
    }

    pub(super) fn launch(&self) -> SandboxArgv {
        self.launch_from(self.root.path(), Vec::new())
    }

    fn launch_from(&self, cwd: &Path, host_environment: Vec<(String, String)>) -> SandboxArgv {
        self.try_launch_from(cwd, host_environment).unwrap()
    }

    fn try_launch_from(
        &self,
        cwd: &Path,
        host_environment: Vec<(String, String)>,
    ) -> Result<SandboxArgv, AcpError> {
        self.try_launch_with(cwd, |config, _| config.host_environment = host_environment)
    }

    fn ordinary(
        &self,
        planned: &Path,
        configure: impl FnOnce(&mut SpawnConfig, &mut SandboxInfo),
    ) -> SandboxArgv {
        self.try_launch_with(self.root.path(), |config, info| {
            config.fork_from = None;
            config.fork_staging = None;
            config.sandbox_store = Some(planned.to_path_buf());
            configure(config, info);
        })
        .unwrap()
    }

    fn try_launch_with(
        &self,
        cwd: &Path,
        configure: impl FnOnce(&mut SpawnConfig, &mut SandboxInfo),
    ) -> Result<SandboxArgv, AcpError> {
        use crate::session::test_support::EnvGuard;
        let _path = crate::session::test_support::path_prepended(self.root.path());
        let _env = EnvGuard::set(&[
            ("DOCKER_HOST", self.binding.runtime.endpoint.as_str()),
            ("CONTAINER_HOST", self.binding.runtime.endpoint.as_str()),
        ]);
        let _clear = EnvGuard::unset(&[
            "DOCKER_CONTEXT",
            "CONTAINER_CONNECTION",
            "CLAUDE_CONFIG_DIR",
        ]);
        let mut info = SandboxInfo {
            enabled: true,
            provider: None,
            image: "fixture".into(),
            container_name: "reused-name".into(),
            container_id: Some("selected-id".into()),
            container_workdir: Some("/workspace".into()),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            workspace_root_identity: None,
        };
        let mut config = super::test_helpers::env_test_spawn_config(cwd.to_owned());
        config.store_agent = "claude".into();
        config.fork_from = Some("receipt-parent".into());
        config.fork_staging = Some(self.staging.clone());
        config.sandbox_store = Some(self.actual.clone());
        configure(&mut config, &mut info);
        config.sandbox_info = Some(info.clone());
        build_sandbox_docker_argv_with_runtime(
            &config,
            &info,
            "/workspace",
            match self.binding.runtime.kind {
                crate::session::ContainerRuntimeName::Docker => {
                    crate::containers::ContainerRuntime::docker()
                }
                crate::session::ContainerRuntimeName::Podman => {
                    crate::containers::ContainerRuntime::podman()
                }
                crate::session::ContainerRuntimeName::AppleContainer => unreachable!(),
            },
        )
    }

    fn set_visible_store(&self, store: &Path) {
        std::fs::write(
            self.root.path().join("volume.json"),
            serde_json::json!([{
                "Driver": "local", "Options": {"type": "none", "o": "bind", "device": store}
            }])
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            self.root.path().join("visible-directory"),
            store.join("projects").to_str().unwrap(),
        )
        .unwrap();
    }

    pub(super) fn set_mounts(&self, extra: Vec<serde_json::Value>, env: Vec<&str>) {
        let mut mounts = vec![serde_json::json!({
            "Type": "volume", "Name": "store-volume", "Source": "/opaque/runtime/data",
            "Destination": "/root/.claude", "RW": true,
        })];
        mounts.extend(extra);
        std::fs::write(self.root.path().join("container.json"), serde_json::json!([{
            "Id": "selected-id", "State": {"Running": true}, "Config": {"Env": env}, "Mounts": mounts,
        }]).to_string()).unwrap();
    }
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

    #[test]
    #[serial_test::serial]
    fn ordinary_sandbox_attests_equivalent_guest_routes_without_rerouting_client() {
        let fixture = StoreRuntimeFixture::new();
        let actual = fixture.root.path().join("ordinary");
        std::fs::create_dir_all(actual.join("projects")).unwrap();
        let actual = actual.canonicalize().unwrap();
        fixture.set_visible_store(&actual);
        fixture.set_mounts(
            vec![],
            vec!["HOME=/root/", "CLAUDE_CONFIG_DIR=/root//.claude"],
        );
        let inspected = fixture.ordinary(&actual, |_, _| {});
        let roots = inspected.attested_roots.unwrap();
        assert_eq!(roots.0.path(), actual);
        assert_eq!(roots.1.path(), actual.join("projects"));
        assert_eq!(
            inspected.conversation_store.as_deref(),
            Some(actual.as_path())
        );

        fixture.set_mounts(
            vec![],
            vec!["HOME=/image", "CLAUDE_CONFIG_DIR=/image/config"],
        );
        for (home, store) in [("/root", "/root/.claude"), ("/root/", "/root//.claude")] {
            let argv = fixture.ordinary(&actual, |config, info| {
                info.extra_env = Some(vec![format!("CLAUDE_CONFIG_DIR={store}")]);
                info.before_start_env = vec![("HOME".into(), home.into())];
                config.host_environment = vec![("HOME".into(), "/fixture/client".into())];
            });
            let binding = argv.store_binding.as_ref().unwrap();
            assert_eq!(
                binding
                    .runtime
                    .command(&[])
                    .get_envs()
                    .find(|(key, _)| *key == "HOME")
                    .and_then(|(_, value)| value),
                Some(std::ffi::OsStr::new("/fixture/client"))
            );
            assert_pairs_delivered_by_env_file(
                &argv,
                &[("HOME", home), ("CLAUDE_CONFIG_DIR", store)],
            );
            assert!(!argv
                .docker_args
                .iter()
                .any(|arg| arg == home || arg == store));
            assert_eq!(argv.attested_roots.as_ref(), Some(&roots));
            assert_eq!(binding.attest_source().as_ref(), Some(&roots));
            assert_eq!(argv.conversation_store.as_deref(), Some(actual.as_path()));
        }
    }

    #[test]
    #[serial_test::serial]
    fn ordinary_sandbox_leaves_mismatched_or_unknown_guest_routes_unattested() {
        let fixture = StoreRuntimeFixture::new();
        let actual = fixture.root.path().join("ordinary");
        std::fs::create_dir_all(actual.join("projects")).unwrap();
        fixture.set_visible_store(&actual);
        for (env, overrides) in [
            (vec!["HOME=/root"], vec!["HOME=/other"]),
            (vec!["HOME=/root"], vec!["CLAUDE_CONFIG_DIR=/other"]),
            (vec!["HOME=/root"], vec!["CLAUDE_CONFIG_DIR="]),
            (vec!["HOME=/other"], vec![]),
            (vec!["HOME=/root", "CLAUDE_CONFIG_DIR=/other"], vec![]),
            (vec!["HOME=/root", "HOME=/other"], vec![]),
            (vec!["HOME=/root", "CLAUDE_CONFIG_DIR"], vec![]),
            (vec![], vec![]),
        ] {
            fixture.set_mounts(vec![], env);
            let argv = fixture.ordinary(&actual, |_, info| {
                info.extra_env = Some(overrides.into_iter().map(str::to_owned).collect());
            });
            assert!(argv.store_binding.is_none());
            assert!(argv.conversation_store.is_none());
            assert!(argv.attested_roots.is_none());
        }
        // Trusted carrier values affect a key named by -e, but not otherwise.
        fixture.set_mounts(vec![], vec!["HOME=/root"]);
        for (value, proven) in [
            ("/root", true),
            ("/root/", true),
            ("/fixture/client", false),
        ] {
            let argv = fixture.ordinary(&actual, |config, _| {
                config.host_environment = vec![("HOME".into(), "/fixture/client".into())];
                config.provider_routing = vec![("HOME".into(), value.into())];
                config.mcp_credentials = vec![("HOME".into(), "/fixture/named".into())].into();
            });
            assert_eq!(argv.attested_roots.is_some(), proven);
            assert_named_without_value(&argv, "HOME", "/fixture/named");
        }
    }

    #[test]
    #[serial_test::serial]
    fn ordinary_sandbox_attests_reused_mount_not_the_planned_store() {
        let fixture = StoreRuntimeFixture::new();
        let actual = fixture.root.path().join("mounted-a");
        let planned = fixture.root.path().join("planned-b");
        std::fs::create_dir_all(actual.join("projects")).unwrap();
        std::fs::create_dir_all(planned.join("projects")).unwrap();
        fixture.set_visible_store(&actual);
        let argv = fixture.ordinary(&planned, |_, _| {});
        let binding = argv.store_binding.unwrap();
        let roots = argv.attested_roots.unwrap();
        let actual = actual.canonicalize().unwrap();
        assert_eq!(argv.conversation_store.as_deref(), Some(actual.as_path()));
        assert_eq!(roots.0.path(), actual);
        assert_eq!(roots.1.path(), actual.join("projects"));
        assert_eq!(binding.attest_source(), Some(roots));
        assert!(std::fs::read_dir(planned.join("projects"))
            .unwrap()
            .next()
            .is_none());
        fixture.set_visible_store(&planned);
        assert!(binding.attest_source().is_none());
    }

    #[test]
    #[serial_test::serial]
    fn ordinary_sandbox_initializes_missing_root_only_in_current_managed_store() {
        let fixture = StoreRuntimeFixture::new();
        let actual = fixture.root.path().join("ordinary");
        let planned = fixture.root.path().join("different");
        std::fs::create_dir(&actual).unwrap();
        std::fs::create_dir(&planned).unwrap();
        fixture.set_visible_store(&actual);
        let deferred = fixture.ordinary(&planned, |_, _| {});
        let binding = deferred.store_binding.unwrap();
        assert!(deferred.conversation_store.is_none());
        assert!(binding.attest_source().is_none());
        assert!(!actual.join("projects").exists());
        assert!(!planned.join("projects").exists());
        let initialized = fixture.ordinary(&actual, |_, _| {});
        let roots = initialized.attested_roots.unwrap();
        assert_eq!(
            roots.1.path(),
            actual.join("projects").canonicalize().unwrap()
        );
        assert_eq!(binding.attest_source(), Some(roots));
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_fork_exec_and_registered_store_use_the_inspected_container() {
        use crate::session::test_support::EnvGuard;
        let fixture = StoreRuntimeFixture::new();
        let launch = |home: &str, store: &str| {
            fixture.try_launch_with(fixture.root.path(), |_, info| {
                info.extra_env = Some(vec![
                    format!("HOME={home}"),
                    format!("CLAUDE_CONFIG_DIR={store}"),
                ]);
            })
        };
        for (home, store) in [("/other", "/root/.claude"), ("/root", "/other")] {
            assert!(matches!(launch(home, store), Err(AcpError::ForkRefused(_))));
        }
        let actual = fixture.actual.canonicalize().unwrap();
        for (home, store) in [("/root", "/root/.claude"), ("/root/", "/root//.claude")] {
            let argv = launch(home, store).unwrap();
            assert_eq!(argv.conversation_store.as_deref(), Some(actual.as_path()));
            assert_eq!(argv.docker_args[argv.exec_prefix_len - 1], "selected-id");
            assert_eq!(
                argv.docker_binary.as_str(),
                fixture.binding.runtime.program.to_str().unwrap()
            );
            let _moved_endpoint = EnvGuard::set(&[("DOCKER_HOST", "tcp://unrelated:2375")]);
            assert_eq!(
                argv.store_binding
                    .unwrap()
                    .verify(&fixture.staging)
                    .unwrap(),
                actual
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_fork_proves_colima_and_custom_unix_stores_before_launch_and_final_verify() {
        use crate::session::ContainerRuntimeName::{Docker, Podman};
        for (kind, endpoint) in [
            (Docker, "unix:///Users/fixture/.colima/default/docker.sock"),
            (Docker, "unix:///custom/docker.sock"),
            (Podman, "unix:///custom/podman.sock"),
        ] {
            let mut fixture = StoreRuntimeFixture::new();
            fixture.use_endpoint(kind, endpoint);
            let argv = fixture.launch();
            let binding = argv.store_binding.unwrap();
            assert!(!binding.runtime.local_mounts);
            assert_eq!(binding.runtime.endpoint, endpoint);
            assert_eq!(argv.docker_args[argv.exec_prefix_len - 1], "selected-id");
            assert_eq!(Path::new(&argv.docker_binary), binding.runtime.program);
            assert_eq!(
                argv.conversation_store.as_deref(),
                Some(binding.store.path())
            );
            assert_eq!(
                binding.verify(&fixture.staging).unwrap(),
                binding.store.path()
            );
            let calls = std::fs::read_to_string(fixture.root.path().join("store-calls")).unwrap();
            assert!(calls.contains("inspect selected-id"));
            assert!(calls.contains("volume inspect store-volume"));
            assert!(calls.contains("aoe-store-proof"));
            std::fs::write(
                fixture.root.path().join("visible-directory"),
                fixture.root.path().join("missing").to_str().unwrap(),
            )
            .unwrap();
            assert!(binding.verify(&fixture.staging).is_err());
            assert!(matches!(
                fixture.try_launch_from(fixture.root.path(), Vec::new()),
                Err(AcpError::ForkRefused(_))
            ));
        }
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_fork_refuses_unresolved_and_remote_endpoints_without_store_probes() {
        use crate::session::ContainerRuntimeName::{Docker, Podman};
        for kind in [Docker, Podman] {
            for endpoint in [
                "",
                "unresolved://context",
                "unix://relative/runtime.sock",
                "unix://",
                "tcp://localhost:2375",
                "ssh://localhost/run/podman.sock",
            ] {
                let mut fixture = StoreRuntimeFixture::new();
                fixture.use_endpoint(kind, endpoint);
                // The runtime would return the nonce correctly if admission let it run.
                let store = AnchoredDir::open(&fixture.actual.canonicalize().unwrap()).unwrap();
                let root = store.child(Path::new("projects")).unwrap();
                fixture
                    .binding
                    .prove_visible_transcripts(&store, &root, Some(&fixture.staging))
                    .unwrap();
                let calls = fixture.root.path().join("store-calls");
                std::fs::remove_file(&calls).unwrap();
                assert!(
                    matches!(
                        fixture.try_launch_from(fixture.root.path(), Vec::new()),
                        Err(AcpError::ForkRefused(_))
                    ),
                    "{kind:?}: {endpoint}"
                );
                for local_mounts in [false, true] {
                    fixture.binding.runtime.local_mounts = local_mounts;
                    assert!(
                        fixture.binding.verify(&fixture.staging).is_err(),
                        "{kind:?}: {endpoint}"
                    );
                }
                assert!(!calls.exists(), "{kind:?}: {endpoint}");
            }
        }
    }

    #[test]
    fn apple_fork_store_uses_inspected_initial_process_environment() {
        let fixture = StoreRuntimeFixture::new();
        let mut apple = fixture.binding.clone();
        apple.runtime.kind = crate::session::ContainerRuntimeName::AppleContainer;
        apple.runtime.endpoint = "local://apple-container".into();
        let payload = |home| {
            serde_json::json!([{
                "id": "selected-id", "status": "running",
                "configuration": {
                    "id": "selected-id", "initProcess": {"environment": [format!("HOME={home}")]},
                    "mounts": [{"type": {"virtiofs": {}}, "source": fixture.actual,
                        "destination": "/root/.claude", "options": []}],
                },
            }])
        };
        std::fs::write(
            fixture.root.path().join("container.json"),
            payload("/root").to_string(),
        )
        .unwrap();
        assert_eq!(
            apple.verify(&fixture.staging).unwrap(),
            std::fs::canonicalize(&fixture.actual).unwrap()
        );
        std::fs::write(
            fixture.root.path().join("container.json"),
            payload("/other").to_string(),
        )
        .unwrap();
        assert!(apple.verify(&fixture.staging).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_runtime_relative_transport_paths_use_worker_cwd() {
        let fixture = StoreRuntimeFixture::new();
        let cwd = fixture.root.path().join("worker");
        std::fs::create_dir_all(cwd.join("relative-config")).unwrap();
        std::fs::write(cwd.join("relative-config/proof"), "worker transport").unwrap();
        let program = fixture.root.path().join("docker");
        let original = fixture.root.path().join("docker-original");
        std::fs::rename(&program, &original).unwrap();
        std::fs::write(&program, format!(
            "#!/bin/sh\n[ -f \"$DOCKER_CONFIG/proof\" ] || exit 43\nif [ \"$1\" = context ]; then echo '{{\"Name\":\"default\",\"Endpoints\":{{\"docker\":{{\"Host\":\"unix:///var/run/docker.sock\"}}}}}}'; else exec {} \"$@\"; fi\n",
            crate::session::environment::shell_escape(&original.to_string_lossy()),
        )).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let argv = fixture.launch_from(
            &cwd,
            vec![
                ("DOCKER_CONFIG".into(), "relative-config".into()),
                ("DOCKER_CONTEXT".into(), "default".into()),
            ],
        );
        assert_eq!(
            argv.conversation_store,
            Some(std::fs::canonicalize(&fixture.actual).unwrap())
        );
        let binding = argv.store_binding.unwrap();
        assert_eq!(binding.runtime.cwd, cwd);
        assert_eq!(
            binding.verify(&fixture.staging).unwrap(),
            std::fs::canonicalize(&fixture.actual).unwrap()
        );
    }

    #[test]
    fn replacing_a_nonce_during_cleanup_preserves_the_replacement() {
        use std::io::Write as _;
        let fixture = StoreRuntimeFixture::new();
        let replacement = std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed = std::sync::Arc::clone(&replacement);
        STORE_PROOF_CLEANUP_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |root, relative| {
                root.remove_file(relative).unwrap();
                root.create_new_regular(relative)
                    .unwrap()
                    .unwrap()
                    .write_all(b"replacement")
                    .unwrap();
                *observed.lock().unwrap() = Some(relative.to_path_buf());
            }))
        });
        assert!(fixture.binding.verify(&fixture.staging).is_err());
        let relative = replacement
            .lock()
            .unwrap()
            .take()
            .expect("cleanup replacement happened");
        assert_eq!(
            std::fs::read(fixture.actual.join("projects").join(relative)).unwrap(),
            b"replacement"
        );
        fixture.staging.verify_store(Some(&fixture.actual)).unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn stale_live_mount_refuses_before_sandbox_adapter_launch() {
        let fixture = StoreRuntimeFixture::new();
        std::fs::write(
            fixture.root.path().join("visible-directory"),
            fixture.root.path().join("missing").to_str().unwrap(),
        )
        .unwrap();
        let result = fixture.try_launch_from(fixture.root.path(), Vec::new());
        assert!(matches!(result, Err(AcpError::ForkRefused(_))));
    }

    #[test]
    fn identical_transcripts_on_a_stale_live_mount_do_not_prove_the_staged_store() {
        let fixture = StoreRuntimeFixture::new();
        let current = fixture
            .actual
            .join("projects/original/receipt-parent.jsonl");
        let old = fixture.root.path().join("old-mount");
        std::fs::create_dir_all(old.join("original")).unwrap();
        std::fs::copy(&current, old.join("original/receipt-parent.jsonl")).unwrap();
        let renamed = fixture.root.path().join("renamed-live-mount");
        std::fs::rename(old, &renamed).unwrap();
        let inspection = std::fs::read(fixture.root.path().join("container.json")).unwrap();
        assert_eq!(
            fixture.binding.verify(&fixture.staging).unwrap(),
            std::fs::canonicalize(&fixture.actual).unwrap()
        );
        std::fs::write(
            fixture.root.path().join("visible-directory"),
            renamed.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&current).unwrap(),
            std::fs::read(renamed.join("original/receipt-parent.jsonl")).unwrap()
        );
        fixture.staging.verify_store(Some(&fixture.actual)).unwrap();
        assert!(fixture.binding.verify(&fixture.staging).is_err());
        assert_eq!(
            std::fs::read(fixture.root.path().join("container.json")).unwrap(),
            inspection
        );
        assert!(!std::fs::read_dir(fixture.actual.join("projects"))
            .unwrap()
            .any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".aoe-store-proof-")
            }));
    }

    #[test]
    fn fork_store_uses_full_selected_runtime_inspection_not_desired_mounts() {
        let fixture = StoreRuntimeFixture::new();
        assert_eq!(
            fixture.binding.verify(&fixture.staging).unwrap(),
            std::fs::canonicalize(&fixture.actual).unwrap()
        );
        // A reused container sees the old bind even if a new config names another store.
        let desired = fixture.root.path().join("desired");
        std::fs::create_dir_all(desired.join("projects")).unwrap();
        assert_ne!(
            fixture.binding.verify(&fixture.staging).unwrap(),
            std::fs::canonicalize(&desired).unwrap()
        );
        let mut stale = fixture.binding.clone();
        stale.store = DirId::from_anchor(&AnchoredDir::open(&desired).unwrap()).unwrap();
        assert!(stale.verify(&fixture.staging).is_err());
        for (target, kind) in [
            ("/root/.claude/projects", "tmpfs"),
            ("/root/.claude/projects/child", "bind"),
            ("/root/.claude/projects/child/file.jsonl", "volume"),
        ] {
            fixture.set_mounts(
                vec![serde_json::json!({
                    "Type": kind, "Source": fixture.actual, "Destination": target, "RW": true,
                })],
                vec!["HOME=/root"],
            );
            assert!(
                fixture.binding.verify(&fixture.staging).is_err(),
                "{target}"
            );
        }
        for environment in [
            vec!["HOME=/elsewhere"],
            vec!["HOME=/root", "CLAUDE_CONFIG_DIR=/old"],
            vec![],
        ] {
            fixture.set_mounts(vec![], environment);
            assert!(fixture.binding.verify(&fixture.staging).is_err());
        }
        fixture.set_mounts(vec![], vec!["HOME=/root"]);
        let mut remote = fixture.binding.clone();
        remote.runtime.endpoint = "ssh://remote/run/podman.sock".into();
        remote.runtime.local_mounts = false;
        assert!(remote.verify(&fixture.staging).is_err());
        std::fs::remove_file(fixture.root.path().join("container.json")).unwrap();
        assert!(fixture.binding.verify(&fixture.staging).is_err());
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
        assert_pairs_delivered_by_env_file(argv, &[(key, value)]);
    }

    fn assert_pairs_delivered_by_env_file(argv: &SandboxArgv, pairs: &[(&str, &str)]) {
        let env_file = argv
            .docker_args
            .iter()
            .position(|a| a == "--env-file")
            .expect("env-file named in argv");
        assert_eq!(argv.docker_args[env_file + 1], "/dev/fd/9");
        assert!(env_file + 1 < argv.exec_prefix_len);
        let mut reader = std::process::Command::new("cat");
        reader.arg("/dev/fd/9");
        argv.target_env
            .as_ref()
            .expect("env-file attached")
            .attach(&mut reader)
            .unwrap();
        let output = String::from_utf8(reader.output().unwrap().stdout).unwrap();
        for &(key, value) in pairs {
            assert!(!argv.docker_args.iter().any(|a| a.contains(key)), "{key}");
            assert!(!argv.inherit_env.iter().any(|(k, _)| k == key), "{key}");
            let expected = format!("{key}={value}");
            assert!(output.lines().any(|line| line == expected), "{key}");
        }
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
