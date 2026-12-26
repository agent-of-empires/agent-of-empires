use std::collections::BTreeSet;

use super::error::{DockerError, Result};
#[cfg(test)]
use super::fresh_inputs::MountSource;
use super::fresh_inputs::{delivered, same_delivery, FreshImage, FreshInputs, Mounted};
use super::runtime::RuntimeKind;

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
    pub provider_inputs: BTreeSet<String>,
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
    /// Whether an existing container holds what a new one would get for every provider
    /// input: the one decision on reusing a container for its providers.
    ///
    /// Compares, in memory, the names this build's providers can set and `created_for`, those
    /// the container was created for. Absence is a value, and which source supplies one does
    /// not matter (see [`FreshInputs`]). A name whose new value cannot be determined is an
    /// error, never a mismatch: the caller removes a container that does not match. So is a
    /// mismatch no new container could be created to fix. Nothing is read without a name.
    ///
    /// `env` is the container's `KEY=value` list. `image` is the image a new container would
    /// use, read only for a variable no other source sets and a path a mount of its parent
    /// feeds, which a volume of the image would cover. `mounts_of` reads
    /// the mounts of the container it names, or of the existing one for `None`. For
    /// `forwards_proxies` see [`FreshInputs::variable`].
    pub(super) fn provider_inputs_match(
        &self,
        kind: RuntimeKind,
        created_for: BTreeSet<String>,
        env: impl FnOnce() -> Result<Vec<String>>,
        image: impl Fn() -> Result<FreshImage>,
        mounts_of: impl Fn(Option<&str>) -> Result<Vec<Mounted>>,
        forwards_proxies: impl Fn(bool) -> Option<bool>,
    ) -> Result<bool> {
        let names: BTreeSet<_> = self.provider_inputs.union(&created_for).collect();
        let (paths, keys): (Vec<&String>, Vec<_>) =
            names.into_iter().partition(|name| name.starts_with('/'));
        let Some(first) = keys.first().or(paths.first()) else {
            return Ok(true);
        };
        let unknown = |name: &str, reason| DockerError::ProviderInputUnknown {
            name: name.to_string(),
            reason,
        };
        let fresh = FreshInputs::new(self, kind).map_err(|reason| unknown(first, reason))?;
        // Docker lists a variable set twice twice, and the container gets the last.
        let value = |env: &[String], key: &str| {
            let mut entries = env.iter().rev();
            entries.find_map(|e| Some(e.strip_prefix(key)?.strip_prefix('=')?.to_string()))
        };
        let env = env()?;
        let read = std::cell::OnceCell::new();
        let image = || -> std::result::Result<&FreshImage, String> {
            if let Some(image) = read.get() {
                return Ok(image);
            }
            let image = image().map_err(|error| {
                format!(
                    "AoE cannot read the image a new container would use, which may set it \
                     ({error}); pull the image, then retry"
                )
            })?;
            Ok(read.get_or_init(|| image))
        };
        let mut differs = None;
        for key in keys {
            let held = value(&env, key);
            let from_image = || {
                let image = image().map_err(|reason| unknown(key, reason))?;
                Ok(value(&image.env, key))
            };
            let planned = fresh.variable(key, from_image, &forwards_proxies)?;
            if planned != held {
                differs = Some(key);
            }
        }
        if !paths.is_empty() {
            let held = mounts_of(None)?;
            let mut planned = fresh.mounts(self, |container| mounts_of(Some(container)))?;
            let at = |mounts: &[Mounted], path: &str| {
                delivered(mounts, path).map_err(|reason| unknown(path, reason))
            };
            for path in &paths {
                let own = planned.iter().any(|m| m.path == std::path::Path::new(path));
                if !own && at(&planned, path)?.is_some() {
                    let image = image().map_err(|reason| unknown(path, reason))?;
                    fresh.add_image_volumes(&mut planned, image);
                    break;
                }
            }
            for path in paths {
                if !same_delivery(&at(&planned, path)?, &at(&held, path)?) {
                    differs = Some(path);
                }
            }
        }
        if let Some(name) = differs {
            fresh.check_env_files(name)?;
        }
        Ok(differs.is_none())
    }

    /// [`Self::provider_inputs_match`] for a Docker container created from `built`.
    #[cfg(test)]
    pub(crate) fn reuses_container_of(&self, built: &ContainerConfig) -> bool {
        let created = docker_env_args(&built.environment);
        let entries = created.target_env.iter().chain(&created.inherit);
        let env = entries
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        let matched = self.provider_inputs_match(
            RuntimeKind::Docker,
            built.provider_inputs.clone(),
            || Ok(env),
            || Ok(FreshImage::default()),
            |_| {
                let mounts = built.volumes.iter().map(|v| {
                    let source = MountSource::Host(v.host_path.clone());
                    Mounted::new(&v.container_path, source, v.read_only)
                });
                Ok(mounts.collect())
            },
            |_| Some(false),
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

    /// Each row's container declares `KEY`, `OLD` (its former agent's) and `/root/key`; the
    /// plan sets `KEY` to 1 by an env file, or by `-e` for `INHERIT`, and binds file `a`, or
    /// for `VOLUME` has the named volume `gcloud` at `/root` instead.
    /// `None` is an unknown, which keeps the container and refuses the launch.
    #[test]
    fn a_container_is_reused_for_what_it_holds() {
        use RuntimeKind::{AppleContainer as Apple, Docker, Podman};
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in [
            ("a", ""),
            ("b", ""),
            ("other", "# OLD=x\n\nOTHER=1\n"),
            ("old", "\u{feff}OLD=w\r\n  OLD=x\r\nUNSET_ON_HOST\n"),
            ("key", "KEY=2\n"),
            ("export", "export OLD=s3cret\n"),
        ] {
            std::fs::write(dir.path().join(file), text).unwrap();
        }
        let host = |file: &str| dir.path().join(file).to_string_lossy().into_owned();
        let (same, bound) = (Some(true), "a:ro");
        // (runtime, extra_run_args with @ for the directory, container env, image env or
        // volume, what is mounted at /root/key or after the `=`, reused)
        #[rustfmt::skip]
        let rows = [
            (Docker, "", "KEY=1 OTHER=x", "", bound, same),
            (Docker, "", "OTHER=x", "", bound, Some(false)),
            (Docker, "", "KEY=1 OLD=x", "", bound, Some(false)),
            (Docker, "", "KEY=1 OLD=x", "OLD=x", bound, same),
            (Docker, "", "KEY=1", "OLD=x", bound, Some(false)),
            // An image that is not there leaves only what no other source sets unknown.
            (Docker, "", "KEY=1 OLD=x", "absent", bound, None),
            (Docker, "-e OLD=x", "KEY=1 OLD=x", "absent", bound, same),
            (Docker, "", "KEY=1", "", "", Some(false)),
            (Docker, "", "KEY=1", "", "b:ro", Some(false)),
            (Docker, "", "KEY=1", "", "a", Some(false)),
            (Docker, "", "KEY=1", "", "volume", Some(false)),
            // An env file AoE can read counts for what it sets.
            (Docker, "--env-file @/other", "KEY=1 OLD=x", "", bound, Some(false)),
            (Docker, "--env-file=@/old", "KEY=1 OLD=x", "", bound, same),
            (Docker, "--env-file=@/old", "KEY=1", "", bound, Some(false)),
            (Docker, "--env-file @/none", "KEY=1", "", bound, None),
            (Docker, "INHERIT --env-file @/none -e OLD=x", "KEY=2 OLD=x", "", bound, None),
            (Docker, "--env-file @/export", "KEY=1", "", bound, None),
            (Podman, "--env-file @/export", "KEY=1", "", bound, same),
            // It outranks AoE's env file but not an `-e`, which outranks both.
            (Docker, "--env-file @/key", "KEY=1 KEY=2", "", bound, same),
            (Docker, "INHERIT --env-file @/key", "KEY=2 KEY=1", "", bound, same),
            (Docker, "-iteKEY=3 --env-file @/key", "KEY=2 KEY=3", "", bound, same),
            (Docker, "--env KEY=3", "KEY=1", "", bound, Some(false)),
            (Docker, "--label -eKEY=3", "KEY=1", "", bound, None),
            // A bare name the host does not set takes the image's away on Docker only.
            (Docker, "-e OLD", "KEY=1", "OLD=x", bound, same),
            (Podman, "-e OLD", "KEY=1 OLD=x", "OLD=x", bound, same),
            (Podman, "--unsetenv OLD", "KEY=1", "OLD=x", bound, same),
            (Podman, "--env-merge OLD=${OLD}y", "KEY=1 OLD=xy", "OLD=x", bound, None),
            (Podman, "--env-merge OTHER=y", "KEY=1", "", bound, same),
            (Podman, "--secret s,type=env,target=OLD", "KEY=1", "", bound, None),
            (Podman, "--secret s,type=env", "KEY=1", "", bound, same),
            // Mounts: the deepest one over the path decides.
            (Docker, "-v @/b:/root/key", "KEY=1", "", bound, None),
            (Docker, "-v @:/root", "KEY=1", "", bound, same),
            (Docker, "--tmpfs /root/key", "KEY=1", "", bound, None),
            (Docker, "-v /root/key", "KEY=1", "", bound, same),
            (Apple, "", "KEY=1", "", "a", same),
            // A container created from a plan matches it, whatever the source's kind.
            (Docker, "VOLUME", "KEY=1", "", "gcloud=/root", same),
            (Podman, "VOLUME", "KEY=1", "", "gcloud=/root", same),
            (Apple, "VOLUME", "KEY=1", "", "gcloud=/root", same),
            (Docker, "VOLUME", "KEY=1", "", "other=/root", Some(false)),
            (Docker, "VOLUME", "KEY=1", "", "", Some(false)),
            (Docker, "VOLUME -v /root/key", "KEY=1", "", "gcloud=/root ANON", same),
            (Docker, "VOLUME", "KEY=1", "/root/key", "gcloud=/root ANON", same),
            (Docker, "VOLUME", "KEY=1", "/root/key", "gcloud=/root", Some(false)),
        ];
        for row in rows {
            let (kind, args, env, image, mounted, reused) = row;
            let entry = |key: &str, value: &str| (key.to_string(), value.to_string());
            let (key, value) = entry("KEY", "1");
            let (inherit, volume) = (args.starts_with("INHERIT"), args.starts_with("VOLUME"));
            let args = args
                .trim_start_matches("INHERIT")
                .trim_start_matches("VOLUME");
            let args = args.replace('@', &host(""));
            let mut plan = ContainerConfig {
                volumes: vec![VolumeMount {
                    host_path: if volume { "gcloud".into() } else { host("a") },
                    container_path: if volume { "/root" } else { "/root/key" }.into(),
                    read_only: !volume,
                }],
                environment: vec![if inherit {
                    EnvEntry::Inherit { key, value }
                } else {
                    EnvEntry::Literal { key, value }
                }],
                provider_inputs: ["KEY", "/root/key"].map(String::from).into(),
                ..Default::default()
            };
            plan.run_policy.extra_run_args = args.split_whitespace().map(String::from).collect();
            let list = |env: &str| Ok(env.split_whitespace().map(String::from).collect());
            let matched = plan.provider_inputs_match(
                kind,
                ["OLD".to_string()].into(),
                || list(env),
                || match image {
                    "absent" => Err(DockerError::InspectFailed(String::new())),
                    path if path.starts_with('/') => Ok(FreshImage {
                        volumes: vec![path.to_string()],
                        ..Default::default()
                    }),
                    env => Ok(FreshImage {
                        env: list(env)?,
                        ..Default::default()
                    }),
                },
                |_| {
                    let mounts = mounted.split_whitespace().map(|mount| {
                        let (source, path) = mount.split_once('=').unwrap_or((mount, "/root/key"));
                        let (source, read_only) = match source.strip_suffix(":ro") {
                            Some(source) => (source, true),
                            None => (source, false),
                        };
                        let source = match source {
                            "a" | "b" => MountSource::Host(host(source)),
                            "ANON" => MountSource::Named("f".repeat(64)),
                            name => MountSource::Named(name.to_string()),
                        };
                        Mounted::new(path, source, read_only)
                    });
                    Ok(mounts.collect())
                },
                |_| None,
            );
            if let Err(error) = &matched {
                assert!(!error.to_string().contains("s3cret"), "{error}");
                assert!(matches!(error, DockerError::ProviderInputUnknown { .. }));
            }
            assert_eq!(matched.ok(), reused, "{row:?}");
        }
        // A failed inspect decides nothing, and nothing is read without a declared name.
        let unread = |names: &[&str]| {
            let failed = || Err(DockerError::InspectFailed(String::new()));
            let names = names.iter().map(|name| name.to_string()).collect();
            let plan = ContainerConfig::default();
            let matched = plan.provider_inputs_match(
                Docker,
                names,
                failed,
                || Err(DockerError::InspectFailed(String::new())),
                |_| Err(DockerError::InspectFailed(String::new())),
                |_| None,
            );
            matched.ok()
        };
        assert_eq!((unread(&["OLD"]), unread(&[])), (None, Some(true)));
        // A container without the label is compared on its own agent's names, if any.
        let unlabelled = crate::session::config::container_config::bundled_provider_inputs;
        assert!(unlabelled("codex").is_empty());
        assert!(unlabelled("work-claude:claude").contains("CLAUDE_CODE_USE_VERTEX"));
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
