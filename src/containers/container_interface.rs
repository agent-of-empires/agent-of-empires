#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VolumeMount {
    pub host_path: String,
    pub container_path: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedMount {
    pub kind: String,
    pub name: Option<String>,
    pub source: Option<String>,
    pub container_path: std::path::PathBuf,
    pub read_only: bool,
}

/// Actual runtime state, never inferred from the desired create configuration.
#[derive(Clone, Debug)]
pub struct InspectedContainer {
    pub id: String,
    pub running: bool,
    pub bind_mounts: Vec<VolumeMount>,
    pub ordinary_mounts: Vec<InspectedMount>,
    pub opaque_mounts: Vec<InspectedMount>,
    /// Apple runtime plugin name; absence on Docker/Podman is not a plugin guess.
    pub runtime_handler: Option<String>,
}

pub fn host_path_for_mounts<'a>(
    volumes: &[VolumeMount],
    shadow_mounts: impl Iterator<Item = &'a str>,
    container_path: &std::path::Path,
    writable: bool,
) -> Option<std::path::PathBuf> {
    if container_path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }
    let (volume, relative) = volumes
        .iter()
        .filter_map(|volume| {
            container_path
                .strip_prefix(std::path::Path::new(&volume.container_path))
                .ok()
                .map(|relative| (volume, relative))
        })
        .max_by_key(|(volume, _)| {
            std::path::Path::new(&volume.container_path)
                .components()
                .count()
        })?;
    let bind_depth = std::path::Path::new(&volume.container_path)
        .components()
        .count();
    let shadow_depth = shadow_mounts
        .filter_map(|mounted| {
            container_path
                .strip_prefix(std::path::Path::new(mounted))
                .ok()
                .map(|_| std::path::Path::new(mounted).components().count())
        })
        .max();
    if shadow_depth.is_some_and(|depth| depth >= bind_depth) || (writable && volume.read_only) {
        return None;
    }
    Some(std::path::Path::new(&volume.host_path).join(relative))
}

pub struct NamedVolumeMount {
    pub volume_name: String,
    pub container_path: String,
}

/// `Inherit` holds a value read from the host and `Literal` one set by configuration; see
/// [`docker_env_args`] for how each reaches the runtime.
#[derive(Debug, Clone, PartialEq)]
pub enum EnvEntry {
    Inherit { key: String, value: String },
    Literal { key: String, value: String },
}

impl EnvEntry {
    pub fn key(&self) -> &str {
        match self {
            EnvEntry::Inherit { key, .. } | EnvEntry::Literal { key, .. } => key,
        }
    }

    pub fn value(&self) -> &str {
        match self {
            EnvEntry::Inherit { value, .. } | EnvEntry::Literal { value, .. } => value,
        }
    }
}

/// Read by the runtime CLI's own HTTP transport, so a container's value on the
/// client's environment would redirect its connection to a TCP engine.
pub(super) fn is_runtime_proxy_key(key: &str) -> bool {
    ["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "ALL_PROXY"]
        .iter()
        .any(|proxy| key.eq_ignore_ascii_case(proxy))
}

pub struct RuntimeEnvArgs {
    pub argv: Vec<String>,
    /// Set these on the spawning `Command`; `-e KEY` reads them from there.
    pub inherit: Vec<(String, String)>,
    /// Deliver these through `TargetEnvFile`, which argv names as an env-file.
    pub target_env: Vec<(String, String)>,
}

/// Argv carries only names. Literals and runtime-client-owned inherited keys target
/// the container through the env-file, never the client's environment, even when
/// the Daemon has no value for that key. Dedupes by key, first wins.
pub fn docker_env_args(entries: &[EnvEntry]) -> RuntimeEnvArgs {
    let mut argv = Vec::with_capacity(entries.len() * 2);
    let mut inherit = Vec::new();
    let mut target_env = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for entry in entries {
        let key = entry.key();
        if !seen.insert(key) {
            continue;
        }
        if matches!(entry, EnvEntry::Inherit { .. }) && !super::is_runtime_client_key(key) {
            argv.push("-e".to_string());
            argv.push(key.to_string());
            inherit.push((key.to_string(), entry.value().to_string()));
        } else {
            target_env.push((key.to_string(), entry.value().to_string()));
        }
    }
    if !target_env.is_empty() {
        argv.push("--env-file".to_string());
        argv.push(crate::session::environment::CONTAINER_EXEC_ENV_PATH.to_string());
    }
    RuntimeEnvArgs {
        argv,
        inherit,
        target_env,
    }
}

/// An unlinked mode-0600 env-file, so nothing remains to clean up after the runtime
/// reads it from the inherited descriptor.
pub(crate) struct TargetEnvFile(std::fs::File);

impl TargetEnvFile {
    pub(crate) fn create(entries: &[(String, String)]) -> std::io::Result<Option<Self>> {
        if entries.is_empty() {
            return Ok(None);
        }
        let file = crate::session::environment::container_env_file(
            entries
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        .map_err(std::io::Error::other)?;
        Ok(Some(Self(file.into_file())))
    }

    pub(crate) fn attach(&self, command: &mut std::process::Command) -> std::io::Result<()> {
        crate::process::inherit_file_at_fd(
            command,
            self.0.try_clone()?,
            crate::session::environment::CONTAINER_EXEC_ENV_FD.into(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunFlag {
    Privileged,
    CapAdd,
    CapDrop,
    SecurityOpt,
}

#[derive(Debug, Default, Clone)]
pub struct RunPolicy {
    pub privileged: bool,
    pub cap_add: Vec<String>,
    pub cap_drop: Vec<String>,
    pub security_opt: Vec<String>,
    pub extra_run_args: Vec<String>,
}

#[derive(Default)]
pub struct ContainerConfig {
    pub working_dir: String,
    pub volumes: Vec<VolumeMount>,
    pub anonymous_volumes: Vec<String>,
    pub named_ignore_volumes: Vec<NamedVolumeMount>,
    /// False unless the paths come from the real project layout; gates volume reclaim.
    pub named_ignore_volumes_authoritative: bool,
    pub environment: Vec<EnvEntry>,
    pub cpu_limit: Option<String>,
    pub memory_limit: Option<String>,
    /// Systemd slice the container's cgroup is created under; `None` when scopes are unavailable.
    pub cgroup_parent: Option<String>,
    pub port_mappings: Vec<String>,
    pub network: Option<String>,
    pub selinux_relabel: bool,
    pub identity_publisher_installed: bool,
    /// Labelled at create so a container built before a file was shared can be told apart.
    pub shared_credential_mounts: Vec<String>,
    /// Labelled at create so a container reused after a tool swap can be told apart.
    pub agent_tool: String,
    /// Labelled at create so the container carries the root it was built against
    /// through an interrupted publication and any later adoption.
    pub workspace_root_identity: Option<crate::session::DirectoryIdentity>,
    pub run_policy: RunPolicy,
}

pub(crate) const SHARED_CREDENTIAL_MOUNTS_LABEL: &str =
    "com.agent-of-empires.shared-credential-mounts";

pub(crate) const AGENT_TOOL_LABEL: &str = "com.agent-of-empires.agent-tool";

/// The workspace root's `dev:ino` when the container was created.
pub(crate) const WORKSPACE_ROOT_LABEL: &str = "com.agent-of-empires.workspace-root";

/// The systemd slice aoe passed as `--cgroup-parent`; read back to start the container the same way.
pub(crate) const CGROUP_PARENT_LABEL: &str = "com.agent-of-empires.cgroup-parent";

impl ContainerConfig {
    pub(crate) fn mount_fingerprint(&self) -> String {
        use sha2::{Digest, Sha256};

        let mut digest = Sha256::new();
        // The plugin MCP mount holds no identity path and is checked on its own at launch.
        let fingerprinted = self
            .volumes
            .iter()
            .filter(|v| v.container_path != crate::session::mcp::plugin_socket::CONTAINER_DIR);
        for volume in fingerprinted {
            for value in [&volume.host_path, &volume.container_path] {
                digest.update((value.len() as u64).to_le_bytes());
                digest.update(value.as_bytes());
            }
            digest.update([u8::from(volume.read_only)]);
        }
        if let Some(home) = self.environment.iter().find(|entry| entry.key() == "HOME") {
            digest.update(b"HOME");
            digest.update((home.value().len() as u64).to_le_bytes());
            digest.update(home.value().as_bytes());
        } else {
            digest.update(b"NO_HOME");
        }
        digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub(crate) fn shared_credential_label(&self) -> String {
        self.shared_credential_mounts.join(",")
    }

    pub(crate) fn host_path_for_container_path(
        &self,
        container_path: &std::path::Path,
        writable: bool,
    ) -> Option<std::path::PathBuf> {
        host_path_for_mounts(
            &self.volumes,
            self.anonymous_volumes.iter().map(String::as_str).chain(
                self.named_ignore_volumes
                    .iter()
                    .map(|volume| volume.container_path.as_str()),
            ),
            container_path,
            writable,
        )
    }

    pub(crate) fn path_is_mounted(
        &self,
        host_path: &std::path::Path,
        container_path: &std::path::Path,
        writable: bool,
    ) -> bool {
        self.host_path_for_container_path(container_path, writable)
            .is_some_and(|mapped| mapped == host_path)
    }

    pub(crate) fn uses_default_container_home(&self) -> bool {
        self.environment
            .iter()
            .find(|entry| entry.key() == "HOME")
            .is_some_and(|entry| entry.value() == "/root")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publisher_home_must_be_explicit_and_is_fingerprinted() {
        let missing = ContainerConfig::default();
        assert!(!missing.uses_default_container_home());

        let mut root = ContainerConfig::default();
        root.environment.push(EnvEntry::Literal {
            key: "HOME".to_string(),
            value: "/root".to_string(),
        });
        assert!(root.uses_default_container_home());

        let mut alternate = ContainerConfig::default();
        alternate.environment.push(EnvEntry::Literal {
            key: "HOME".to_string(),
            value: "/alternate".to_string(),
        });
        assert!(!alternate.uses_default_container_home());
        assert_ne!(root.mount_fingerprint(), alternate.mount_fingerprint());
        assert_ne!(missing.mount_fingerprint(), root.mount_fingerprint());
    }

    #[test]
    fn docker_env_args_keeps_order_hides_inherited_values_and_takes_the_first_key() {
        let inherit = |key: &str, value: &str| EnvEntry::Inherit {
            key: key.to_string(),
            value: value.to_string(),
        };
        let literal = |key: &str, value: &str| EnvEntry::Literal {
            key: key.to_string(),
            value: value.to_string(),
        };
        // (entries, expected argv, expected inherited pairs, expected env-file pairs,
        // values that must not reach argv)
        type EnvCase = (
            Vec<EnvEntry>,
            &'static [&'static str],
            &'static [(&'static str, &'static str)],
            &'static [(&'static str, &'static str)],
            &'static [&'static str],
        );
        let cases: [EnvCase; 8] = [
            (
                vec![inherit("GH_TOKEN", "ghp_secret")],
                &["-e", "GH_TOKEN"],
                &[("GH_TOKEN", "ghp_secret")],
                &[],
                &["ghp_secret"],
            ),
            (
                vec![literal("API_KEY", "sk-literal")],
                &["--env-file", "/dev/fd/9"],
                &[],
                &[("API_KEY", "sk-literal")],
                &["API_KEY", "sk-literal"],
            ),
            (
                vec![literal("HOME", "/root")],
                &["--env-file", "/dev/fd/9"],
                &[],
                &[("HOME", "/root")],
                &["/root"],
            ),
            (
                vec![
                    inherit("SECRET", "s3cr3t"),
                    literal("TERM", "xterm"),
                    inherit("TOKEN", "tok"),
                ],
                &["-e", "SECRET", "-e", "TOKEN", "--env-file", "/dev/fd/9"],
                &[("SECRET", "s3cr3t"), ("TOKEN", "tok")],
                &[("TERM", "xterm")],
                &["s3cr3t", "xterm"],
            ),
            (vec![], &[], &[], &[], &[]),
            (
                vec![
                    inherit("GH_TOKEN", "ghp_first"),
                    literal("GH_TOKEN", "literal_should_be_skipped"),
                    inherit("OTHER", "kept"),
                ],
                &["-e", "GH_TOKEN", "-e", "OTHER"],
                &[("GH_TOKEN", "ghp_first"), ("OTHER", "kept")],
                &[],
                &["literal_should_be_skipped"],
            ),
            (
                vec![
                    inherit("DOCKER_HOST", ""),
                    literal("DOCKER_HOST", "FAKE_LOSING_ENDPOINT"),
                    inherit("AOE_MULTILINE", "FAKE_FIRST\nFAKE_SECOND"),
                    literal("AOE_MULTILINE", "FAKE_LOSING_LITERAL"),
                ],
                &["-e", "AOE_MULTILINE", "--env-file", "/dev/fd/9"],
                &[("AOE_MULTILINE", "FAKE_FIRST\nFAKE_SECOND")],
                &[("DOCKER_HOST", "")],
                &["FAKE_LOSING_ENDPOINT", "FAKE_FIRST", "FAKE_LOSING_LITERAL"],
            ),
            (
                vec![
                    literal("AOE_MULTILINE", "FAKE_LITERAL"),
                    inherit("AOE_MULTILINE", "FAKE_LOSING\nFAKE_MULTILINE"),
                    inherit("AOE_EMPTY", ""),
                    literal("AOE_EMPTY", "FAKE_LOSING_EMPTY"),
                ],
                &["-e", "AOE_EMPTY", "--env-file", "/dev/fd/9"],
                &[("AOE_EMPTY", "")],
                &[("AOE_MULTILINE", "FAKE_LITERAL")],
                &["FAKE_LITERAL", "FAKE_LOSING", "FAKE_LOSING_EMPTY"],
            ),
        ];
        let owned = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        for (entries, expected_argv, expected_inherit, expected_target, secrets) in cases {
            let RuntimeEnvArgs {
                argv,
                inherit: inherited,
                target_env,
            } = docker_env_args(&entries);
            assert_eq!(argv, expected_argv);
            assert_eq!(inherited, owned(expected_inherit));
            assert_eq!(target_env, owned(expected_target));
            for secret in secrets {
                assert!(
                    !argv.iter().any(|a| a.contains(secret)),
                    "{secret} leaked into argv"
                );
            }
        }
    }

    #[test]
    fn docker_env_args_moves_target_proxies_off_the_client() {
        let owned_keys = [
            "DOCKER_HOST",
            "DOCKER_CONTEXT",
            "DOCKER_CONFIG",
            "DOCKER_CUSTOM_HEADERS",
            "DOCKER_API_VERSION",
            "CONTAINER_HOST",
            "CONTAINER_CONNECTION",
            "PODMAN_CONNECTIONS_CONF",
            "SSL_CERT_FILE",
            "HOME",
            "PATH",
            "HTTP_PROXY",
            "hTtPs_PrOxY",
            "nO_pRoXy",
            "aLl_PrOxY",
            "cOnTaInEr_PrOxY",
        ];
        let mut entries: Vec<_> = owned_keys
            .iter()
            .map(|key| EnvEntry::Inherit {
                key: key.to_string(),
                value: "FAKE_TARGET_VALUE".to_string(),
            })
            .collect();
        entries.push(EnvEntry::Inherit {
            key: "AOE_MULTILINE".to_string(),
            value: "FAKE_FIRST\nFAKE_SECOND".to_string(),
        });

        let env = docker_env_args(&entries);

        assert_eq!(
            env.argv,
            ["-e", "AOE_MULTILINE", "--env-file", "/dev/fd/9"].map(str::to_string)
        );
        assert_eq!(
            env.inherit,
            [(
                "AOE_MULTILINE".to_string(),
                "FAKE_FIRST\nFAKE_SECOND".to_string()
            )]
        );
        assert_eq!(
            env.target_env,
            owned_keys.map(|key| (key.to_string(), "FAKE_TARGET_VALUE".to_string()))
        );
    }

    #[test]
    fn container_path_mapping_respects_shadow_volumes() {
        let mut config = ContainerConfig::default();
        config.volumes.push(VolumeMount {
            host_path: "/host/project".to_string(),
            container_path: "/workspace/project".to_string(),
            read_only: false,
        });
        let source = std::path::Path::new("/workspace/project/src/lib.rs");
        assert_eq!(
            config.host_path_for_container_path(source, false),
            Some(std::path::PathBuf::from("/host/project/src/lib.rs"))
        );
        assert_eq!(
            config.host_path_for_container_path(
                std::path::Path::new("/workspace/project/../other/file.jsonl"),
                false
            ),
            None,
            "a traversal component must not resolve outside the matched bind"
        );

        let settings = std::path::Path::new("/workspace/project/.prime/agent/settings.json");
        config
            .anonymous_volumes
            .push("/workspace/project/.prime".to_string());
        assert_eq!(config.host_path_for_container_path(settings, false), None);

        config.anonymous_volumes.clear();
        config.named_ignore_volumes.push(NamedVolumeMount {
            volume_name: "aoe-prime-shadow".to_string(),
            container_path: "/workspace/project/.prime".to_string(),
        });
        assert_eq!(config.host_path_for_container_path(settings, false), None);
        assert_eq!(
            config.host_path_for_container_path(source, false),
            Some(std::path::PathBuf::from("/host/project/src/lib.rs"))
        );
    }
}
