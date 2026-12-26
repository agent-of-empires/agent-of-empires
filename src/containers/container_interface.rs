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
const RUNTIME_PROXY_KEYS: &[&str] = &["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "ALL_PROXY"];

pub struct RuntimeEnvArgs {
    pub argv: Vec<String>,
    /// Set these on the spawning `Command`; `-e KEY` reads them from there.
    pub inherit: Vec<(String, String)>,
    /// Deliver these through `TargetEnvFile`, which argv names as an env-file.
    pub target_env: Vec<(String, String)>,
}

/// Argv carries only names. Configured literals target the container, so they never
/// touch the client's environment, where `HOME`, `LD_PRELOAD` or `SSL_CERT_FILE`
/// would change the runtime CLI itself. Dedupes by key, first wins.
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
        let is_proxy = RUNTIME_PROXY_KEYS
            .iter()
            .any(|proxy| key.eq_ignore_ascii_case(proxy));
        if matches!(entry, EnvEntry::Inherit { .. }) && !is_proxy {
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

/// The file a bind reads, however its source is spelled.
fn canonical_source(host_path: &str) -> String {
    std::fs::canonicalize(host_path).map_or_else(
        |_| host_path.to_string(),
        |p| p.to_string_lossy().into_owned(),
    )
}

/// The values `args` gives the flag `long`, or its one-letter form `short`.
fn flag_values<'a>(
    args: &'a [String],
    short: &'a str,
    long: &'a str,
) -> impl Iterator<Item = &'a str> {
    args.iter().enumerate().filter_map(move |(i, arg)| {
        if arg == short || arg == long {
            return args.get(i + 1).map(String::as_str);
        }
        if arg.starts_with("--") {
            return arg.strip_prefix(long)?.strip_prefix('=');
        }
        let value = arg.strip_prefix(short)?;
        Some(value.strip_prefix('=').unwrap_or(value))
    })
}

/// Whether the raw run arguments `args` set the variable or mount the container path `name`.
fn raw_args_set(args: &[String], name: &str) -> bool {
    if !name.starts_with('/') {
        return flag_values(args, "-e", "--env").any(|v| v.split('=').next() == Some(name));
    }
    flag_values(args, "-v", "--volume").any(|v| {
        let mut parts = v.split(':');
        let first = parts.next();
        parts.next().or(first) == Some(name)
    }) || flag_values(args, "--mount", "--mount")
        .flat_map(|v| v.split(','))
        .filter_map(|field| field.split_once('='))
        .any(|(key, path)| matches!(key, "dst" | "destination" | "target") && path == name)
        || flag_values(args, "--tmpfs", "--tmpfs").any(|v| v.split(':').next() == Some(name))
}

/// Whether `args` can set variables they do not name.
fn raw_args_set_unnamed_env(args: &[String]) -> bool {
    args.iter().any(|arg| {
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        matches!(
            flag,
            "--env-file" | "--env-host" | "--env-merge" | "--secret"
        )
    })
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
    /// The variables and container paths (those start with `/`) the agent's providers can
    /// set or mount. Labelled at create by name, never with a value or a host path.
    pub provider_inputs: std::collections::BTreeSet<String>,
    /// Labelled at create so the container carries the root it was built against
    /// through an interrupted publication and any later adoption.
    pub workspace_root_identity: Option<crate::session::DirectoryIdentity>,
    pub run_policy: RunPolicy,
}

pub(crate) const SHARED_CREDENTIAL_MOUNTS_LABEL: &str =
    "com.agent-of-empires.shared-credential-mounts";

pub(crate) const AGENT_TOOL_LABEL: &str = "com.agent-of-empires.agent-tool";

pub(crate) const PROVIDER_INPUTS_LABEL: &str = "com.agent-of-empires.provider-inputs";

/// The workspace root's `dev:ino` when the container was created.
pub(crate) const WORKSPACE_ROOT_LABEL: &str = "com.agent-of-empires.workspace-root";

/// The systemd slice aoe passed as `--cgroup-parent`; read back to start the container the same way.
pub(crate) const CGROUP_PARENT_LABEL: &str = "com.agent-of-empires.cgroup-parent";

impl ContainerConfig {
    /// Whether a container labelled `label` holds what this build would deliver for every
    /// provider input: the one decision on reusing a container for its providers.
    ///
    /// Compares, in memory, the names this build's providers can set and those the label
    /// lists, absence included; a label that does not parse lists none. Which entry supplies
    /// a value does not matter. A variable the build leaves unset may still come from the
    /// container's image, or from an `extra_run_args` source that does not name it, such as
    /// `--env-file`. A name `extra_run_args` sets itself is skipped: those arguments outrank
    /// the build's, and no container is compared on them. Nothing is read when no name is
    /// left.
    ///
    /// `env` is the container's `KEY=value` list and `image_env` its image's.
    pub(crate) fn provider_inputs_match<E>(
        &self,
        label: Option<&str>,
        env: impl FnOnce() -> Result<Vec<String>, E>,
        image_env: impl FnOnce() -> Result<Vec<String>, E>,
        binds: impl FnOnce() -> Result<Vec<VolumeMount>, E>,
    ) -> Result<bool, E> {
        let mut names = self.provider_inputs.clone();
        let created_for = label.and_then(|label| serde_json::from_str::<Vec<String>>(label).ok());
        names.extend(created_for.into_iter().flatten());
        let raw = &self.run_policy.extra_run_args;
        names.retain(|name| !raw_args_set(raw, name));
        let (paths, keys): (Vec<_>, Vec<_>) = names.iter().partition(|name| name.starts_with('/'));
        if names.is_empty() {
            return Ok(true);
        }
        let env = env()?;
        fn value<'a>(env: &'a [String], key: &str) -> Option<&'a str> {
            env.iter()
                .find_map(|entry| entry.strip_prefix(key)?.strip_prefix('='))
        }
        let mut unplanned = Vec::new();
        for key in keys {
            let held = value(&env, key);
            // The first entry per key is the one the runtime gets.
            let planned = self.environment.iter().find(|entry| entry.key() == key);
            match (planned.map(EnvEntry::value), held) {
                (None, Some(held)) => unplanned.push((key, held)),
                (planned, held) if planned != held => return Ok(false),
                _ => {}
            }
        }
        if !unplanned.is_empty() && !raw_args_set_unnamed_env(raw) {
            let image = image_env()?;
            if (unplanned.iter()).any(|(key, held)| value(&image, key) != Some(*held)) {
                return Ok(false);
            }
        }
        if paths.is_empty() {
            return Ok(true);
        }
        let binds = binds()?;
        let bound = |volumes: &[VolumeMount], path: &str| {
            let volume = volumes.iter().find(|v| v.container_path == path)?;
            Some((canonical_source(&volume.host_path), volume.read_only))
        };
        Ok(paths
            .into_iter()
            .all(|path| bound(&self.volumes, path) == bound(&binds, path)))
    }

    /// [`Self::provider_inputs_match`] for a container created from `built`.
    #[cfg(test)]
    pub(crate) fn reuses_container_of(&self, built: &ContainerConfig) -> bool {
        let label = serde_json::to_string(&built.provider_inputs).unwrap();
        let mut env: Vec<String> = Vec::new();
        for entry in &built.environment {
            env.push(format!("{}={}", entry.key(), entry.value()));
        }
        let matched = self.provider_inputs_match(
            Some(&label),
            || Ok::<_, std::convert::Infallible>(env),
            || Ok(Vec::new()),
            || Ok(built.volumes.clone()),
        );
        matched.unwrap()
    }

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
    fn a_container_is_reused_for_what_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let bind = |file: &str, read_only| {
            let host = dir.path().join(file);
            std::fs::write(&host, "").unwrap();
            vec![VolumeMount {
                host_path: host.to_string_lossy().into_owned(),
                container_path: "/root/key".into(),
                read_only,
            }]
        };
        let mut plan = ContainerConfig {
            volumes: bind("a", true),
            environment: vec![EnvEntry::Literal {
                key: "KEY".into(),
                value: "1".into(),
            }],
            provider_inputs: ["KEY", "/root/key"].map(String::from).into(),
            ..Default::default()
        };
        let label = r#"["OLD"]"#;
        // (label, container env, image env, container binds, reused)
        for (case, label, env, image, binds, reused) in [
            (
                "same",
                Some(label),
                "KEY=1 OTHER=x",
                "",
                bind("a", true),
                true,
            ),
            ("unlabelled", None, "KEY=2", "", bind("a", true), false),
            ("unset", Some(label), "OTHER=x", "", bind("a", true), false),
            (
                "old key left",
                Some(label),
                "KEY=1 OLD=x",
                "",
                bind("a", true),
                false,
            ),
            (
                "image key",
                Some(label),
                "KEY=1 OLD=x",
                "OLD=x",
                bind("a", true),
                true,
            ),
            (
                "unreadable label",
                Some("{"),
                "KEY=1 OLD=x",
                "",
                bind("a", true),
                true,
            ),
            ("no bind", Some(label), "KEY=1", "", Vec::new(), false),
            (
                "other file",
                Some(label),
                "KEY=1",
                "",
                bind("b", true),
                false,
            ),
            (
                "writable",
                Some(label),
                "KEY=1",
                "",
                bind("a", false),
                false,
            ),
        ] {
            let list = |env: &str| env.split(' ').map(String::from).collect::<Vec<_>>();
            let matched = plan.provider_inputs_match(
                label,
                || Ok::<_, ()>(list(env)),
                || Ok(list(image)),
                || Ok(binds),
            );
            assert_eq!(matched, Ok(reused), "{case}");
        }
        let unread = |plan: &ContainerConfig, label| {
            plan.provider_inputs_match(label, || Err(()), || Err(()), || Err(()))
        };
        assert_eq!(
            unread(&plan, None),
            Err(()),
            "a failed inspect decides nothing"
        );
        for (args, skipped) in [
            ("-eKEY=2 -v=/x:/root/key", true),
            ("--env KEY --mount type=bind,src=/x,dst=/root/key", true),
            ("--env=KEY=2 --volume /x:/root/key:ro", true),
            ("-e KEY_2=x -v /x:/root/key", false),
            ("--label KEY=2 -v /x:/root/key", false),
            ("-e KEY=2 -v /root/key:/x", false),
        ] {
            plan.run_policy.extra_run_args = args.split(' ').map(String::from).collect();
            let expected = if skipped { Ok(true) } else { Err(()) };
            assert_eq!(unread(&plan, None), expected, "{args}");
        }
        plan.run_policy.extra_run_args = vec!["--env-file=/x".into()];
        for (env, reused) in [("KEY=1 OLD=x", true), ("KEY=2 OLD=x", false)] {
            let env = env.split(' ').map(String::from).collect();
            let binds = bind("a", true);
            let matched =
                plan.provider_inputs_match(Some(label), || Ok(env), || Err(()), || Ok(binds));
            assert_eq!(
                matched,
                Ok(reused),
                "an env file may set what the plan does not"
            );
        }
        plan.run_policy.extra_run_args.clear();
        plan.provider_inputs.clear();
        assert_eq!(unread(&plan, None), Ok(true), "no provider on either side");
        assert_eq!(
            unread(&plan, Some(label)),
            Err(()),
            "the old agent's names count"
        );
    }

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
        let cases: [EnvCase; 6] = [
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
        let target = "http://user:pass@proxy.container.internal:3128";
        let entries = [
            EnvEntry::Literal {
                key: "HTTP_PROXY".to_string(),
                value: target.to_string(),
            },
            EnvEntry::Inherit {
                key: "https_proxy".to_string(),
                value: target.to_string(),
            },
            EnvEntry::Literal {
                key: "NO_PROXY".to_string(),
                value: "container.internal".to_string(),
            },
            EnvEntry::Inherit {
                key: "GH_TOKEN".to_string(),
                value: "ghp_secret".to_string(),
            },
        ];

        let env = docker_env_args(&entries);

        assert_eq!(
            env.argv,
            ["-e", "GH_TOKEN", "--env-file", "/dev/fd/9"].map(str::to_string)
        );
        assert_eq!(
            env.inherit,
            [("GH_TOKEN".to_string(), "ghp_secret".to_string())]
        );
        assert_eq!(
            env.target_env,
            [
                ("HTTP_PROXY".to_string(), target.to_string()),
                ("https_proxy".to_string(), target.to_string()),
                ("NO_PROXY".to_string(), "container.internal".to_string()),
            ]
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
