use std::collections::{BTreeMap, BTreeSet};

use super::error::{DockerError, Result};
use super::fresh_inputs::{
    covering, delivered, differ_in_depth, is_staged, same_file_here, seen, source_digests,
    Delivered, FreshImage, FreshInputs, HostFiles, MountSource, Mounted, UNKNOWN_SOURCE,
};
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
    /// Frozen host transport for an attested sandbox switch, never a container variable.
    pub(crate) switch_runtime: Option<super::RuntimeExecutionSnapshot>,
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
    /// Labelled in place of `provider_inputs`, which it repeats. Set just before the create,
    /// from the final config.
    pub(crate) provider_sources: Option<ProviderSources>,
    /// Labelled at create so the container carries the root it was built against
    /// through an interrupted publication and any later adoption.
    pub workspace_root_identity: Option<crate::session::DirectoryIdentity>,
    /// Labelled at create by an agent or provider switch, see `Instance::unsaved_container`.
    pub(crate) switch: Option<String>,
    pub run_policy: RunPolicy,
}

pub(crate) const SHARED_CREDENTIAL_MOUNTS_LABEL: &str =
    "com.agent-of-empires.shared-credential-mounts";

pub(crate) const AGENT_TOOL_LABEL: &str = "com.agent-of-empires.agent-tool";

pub(crate) const PROVIDER_INPUTS_LABEL: &str = "com.agent-of-empires.provider-inputs";

/// Which provider inputs a container got from the sources AoE reads, when it was created.
/// Holds names, container paths and digests of host paths, never a value or a host path.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProviderSources {
    inputs: BTreeSet<String>,
    /// The variables something other than the image set.
    set: BTreeSet<String>,
    /// The mounts over a declared path, and whether each brings something from outside the
    /// container. A volume the image declares is left out.
    mounted: BTreeMap<String, bool>,
    /// `source_digests` of the source each bind of `mounted` was asked with. An engine can
    /// report another path for it, even a new one for every container, or a link by its own
    /// name wherever it leads now.
    #[serde(default)]
    binds: BTreeMap<String, [String; 2]>,
}

/// The provider-inputs label.
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum CreatedFor {
    /// The declared names alone: the container has no record of their sources.
    Names(BTreeSet<String>),
    Sources(ProviderSources),
}

impl CreatedFor {
    fn names(&self) -> &BTreeSet<String> {
        match self {
            Self::Names(names) => names,
            Self::Sources(sources) => &sources.inputs,
        }
    }

    /// The record, if it covers `name`.
    fn sources_of(&self, name: &str) -> Option<&ProviderSources> {
        match self {
            Self::Sources(sources) if sources.inputs.contains(name) => Some(sources),
            _ => None,
        }
    }

    /// Whether the bind `held` was asked for with `source`, going by the record or, without
    /// one, by the source the runtime reports. One the engine made up shows no change and counts
    /// as unchanged: a new container would report such a path again.
    fn asked_for(&self, held: &Mounted, source: &str) -> bool {
        let over = |name: &String| std::path::Path::new(name).starts_with(&held.path);
        match self {
            Self::Sources(sources) if sources.inputs.iter().any(over) => {
                let asked = sources.binds.get(&*held.path.to_string_lossy());
                asked.is_some_and(|asked| *asked == source_digests(source))
            }
            _ => held.host().is_some_and(is_staged),
        }
    }

    /// Whether the source the bind `held` reports leads to another file here than the bind got.
    fn led_elsewhere(&self, held: &Mounted) -> bool {
        let Self::Sources(sources) = self else {
            return false;
        };
        let recorded = sources.binds.get(&*held.path.to_string_lossy());
        recorded
            .zip(held.host())
            .is_some_and(|([file, _], source)| {
                let [now, _] = source_digests(source);
                *file != now
            })
    }
}

/// Whose image to read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ImageOf {
    /// The one the existing container was created from.
    Container,
    /// The one a new container would be created from.
    Replacement,
}

/// The way out of a refusal that a new container settles; the TUI and CLI have no such action.
pub(super) const RECREATE: &str = "recreate the container from the web dashboard (More > \
                                   Recreate container) or remove it";

/// The workspace root's `dev:ino` when the container was created.
pub(crate) const WORKSPACE_ROOT_LABEL: &str = "com.agent-of-empires.workspace-root";

/// The agent or provider switch that created the container.
pub(crate) const SWITCH_LABEL: &str = "com.agent-of-empires.switch";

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
    /// mismatch no new container could be created to fix, and one a new container may repeat,
    /// because the existing one holds what no source AoE reads gave it (`created_for`). A
    /// container without a record for the name is replaced, which writes one, except on
    /// Podman, whose `containers.conf` is such a source. Nothing is read without a name.
    ///
    /// `env` is the container's `KEY=value` list. `image` is read only for a variable no
    /// other source sets and a path a mount of its parent feeds, which a volume of the image
    /// would cover. `mounts_of` reads the mounts of the container it names, or of the existing
    /// one for `None`. For `forwards_proxies` see [`FreshInputs::variable`]. `host_files` is
    /// asked only for a bind over a path, and `made_up` whether the runtime named a volume
    /// itself, only for one nothing else explains.
    #[allow(
        clippy::too_many_arguments,
        reason = "explicit probes model the engine inputs without mutating the existing guest"
    )]
    pub(super) fn provider_inputs_match(
        &self,
        kind: RuntimeKind,
        created_for: CreatedFor,
        env: impl FnOnce() -> Result<Vec<String>>,
        image: impl Fn(ImageOf) -> Result<FreshImage>,
        mounts_of: impl Fn(Option<&str>) -> Result<Vec<Mounted>>,
        forwards_proxies: impl Fn(bool) -> Option<bool>,
        host_files: impl Fn() -> HostFiles,
        made_up: impl Fn(&str) -> bool,
    ) -> Result<bool> {
        let names: BTreeSet<_> = self.provider_inputs.union(created_for.names()).collect();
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
        let created_from = || {
            image(ImageOf::Container).map_err(|error| {
                tracing::warn!(target: "containers.runtime", %error, "cannot read the container's image");
                format!(
                    "AoE cannot read the image the container was created from, which may have \
                     set it; {RECREATE}"
                )
            })
        };
        // Apple Container has no configuration that adds a variable or a mount.
        let all_seen = kind == RuntimeKind::AppleContainer;
        let without_record = kind != RuntimeKind::Podman;
        let read = std::cell::OnceCell::new();
        let image = || -> std::result::Result<&FreshImage, String> {
            if let Some(image) = read.get() {
                return Ok(image);
            }
            let image = image(ImageOf::Replacement).map_err(|error| {
                tracing::warn!(target: "containers.runtime", %error, "cannot read a new container's image");
                "AoE cannot read the image a new container would use, which may set it; pull the \
                 image, then retry"
                    .to_owned()
            })?;
            Ok(read.get_or_init(|| image))
        };
        let mut differs = None;
        for key in keys {
            let held = value(&env, key);
            let left_to_image = std::cell::Cell::new(false);
            let from_image = || {
                left_to_image.set(true);
                let image = image().map_err(|reason| unknown(key, reason))?;
                Ok(value(&image.env, key))
            };
            let planned = fresh.variable(key, from_image, &forwards_proxies)?;
            if planned == held {
                continue;
            }
            // Anything but the image outranks every source AoE does not read.
            let settled = held.is_none() || planned.is_some() && !left_to_image.get();
            let known = || {
                let sources = created_for.sources_of(key);
                let recorded = sources.map_or(without_record, |sources| sources.set.contains(key));
                Ok(all_seen || recorded || value(&created_from()?.env, key) == held)
            };
            if !settled && !known().map_err(|reason| unknown(key, reason))? {
                let reason = format!(
                    "the container holds a value that AoE did not see a source for when \
                     it was created, such as `[containers] env` or `env_host` in Podman's \
                     containers.conf, so a new one may hold it too; set the variable in \
                     sandbox.environment or with `-e` in sandbox.extra_run_args, or take it out \
                     of the runtime's configuration and {RECREATE}"
                );
                return Err(unknown(key, reason));
            }
            differs = Some(key);
        }
        if !paths.is_empty() {
            let mut held = mounts_of(None)?;
            let mut planned = fresh.mounts(self, |container| mounts_of(Some(container)))?;
            let at = |mounts: &[Mounted], path: &str| {
                delivered(mounts, path).map_err(|reason| unknown(path, reason))
            };
            let read = std::cell::OnceCell::new();
            let files = || *read.get_or_init(&host_files);
            let over = |mount: &&mut Mounted| {
                let mut paths = paths.iter().map(std::path::Path::new);
                paths.any(|path| path.starts_with(&mount.path))
            };
            for mount in held.iter_mut().filter(over) {
                let same_path = planned.iter().rev().find(|new| new.path == mount.path);
                if let Some(source) = same_path.and_then(Mounted::host) {
                    let differs = mount.host().is_some_and(|held| held != source);
                    if differs && created_for.asked_for(mount, source) {
                        mount.set_host(source);
                    }
                }
                // Equal names say nothing about a link that leads elsewhere since.
                if created_for.led_elsewhere(mount)
                    && mount.host().is_some_and(|held| files().include(held))
                {
                    mount.set_host(UNKNOWN_SOURCE);
                }
            }
            let as_seen = |named: &Delivered, mounts: &[Mounted], path: &str| match named {
                Some((MountSource::Host(_) | MountSource::Shallow(_), ..)) => {
                    seen(named, mounts, path, files())
                }
                _ => (named.clone(), false),
            };
            for path in &paths {
                let own = planned.iter().any(|m| m.path == std::path::Path::new(path));
                if !own && as_seen(&at(&planned, path)?, &planned, path).0.is_some() {
                    let image = image().map_err(|reason| unknown(path, reason))?;
                    fresh.add_image_volumes(&mut planned, image);
                    break;
                }
            }
            for path in paths {
                let declared = |at: &std::path::Path| -> std::result::Result<bool, String> {
                    let volumes = created_from()?.volumes;
                    Ok(volumes.iter().any(|v| std::path::Path::new(v) == at))
                };
                let anonymous = |mount: &Mounted| -> std::result::Result<bool, String> {
                    let sources = created_for.sources_of(path);
                    let recorded = sources
                        .and_then(|sources| sources.mounted.get(&*mount.path.to_string_lossy()));
                    if let Some(outside) = recorded {
                        return Ok(!outside);
                    }
                    let still = |m: &Mounted| m.path == mount.path && m.is_empty();
                    if sources.is_none() && planned.iter().any(still) {
                        return Ok(true);
                    }
                    // Apple Container mounts only what it is asked for.
                    if all_seen {
                        return Ok(false);
                    }
                    // Podman's `containers.conf` can ask for an anonymous volume too.
                    let named_by_runtime =
                        matches!(&mount.source, MountSource::Named(name) if made_up(name));
                    Ok(named_by_runtime || declared(&mount.path)?)
                };
                let mut new = at(&planned, path)?;
                let mut old = at(&held, path)?;
                if new != old {
                    let over = covering(&held, path).filter(|mount| mount.may_be_anonymous());
                    let over = over.map(|mount| (mount.path.clone(), anonymous(mount)));
                    if let Some((over, anonymous)) = over {
                        if anonymous.map_err(|reason| unknown(path, reason))? {
                            let mounts = held.iter_mut().filter(|mount| mount.path == over);
                            mounts.for_each(|mount| mount.source = MountSource::Empty);
                            old = None;
                        }
                    }
                }
                let (mut open, mut linked) = (false, false);
                if new != old {
                    linked = same_file_here(&new, &old);
                    let (planned_here, new_open) = as_seen(&new, &planned, path);
                    let (held_here, old_open) = as_seen(&old, &held, path);
                    // A bind that surely brings a file differs from one that may bring none.
                    open = (new_open || old_open)
                        && (new_open || planned_here.is_none())
                        && (old_open || held_here.is_none());
                    (new, old) = (planned_here, held_here);
                }
                if new == old {
                    let recorded = created_for.sources_of(path).into_iter();
                    let recorded = recorded.flat_map(|sources| &sources.mounted);
                    let recorded = recorded.filter(|(_, outside)| **outside).map(|(at, _)| at);
                    if FreshInputs::withdrew_unreported(path, &planned, &held, recorded) {
                        differs = Some(path);
                    }
                    continue;
                }
                let known = |mount: &Mounted| {
                    let sources = created_for.sources_of(path);
                    let recorded = sources.map_or(without_record, |sources| {
                        let outside = sources.mounted.get(&*mount.path.to_string_lossy());
                        outside.is_some_and(|outside| *outside || mount.is_empty())
                    });
                    if all_seen || recorded || !mount.is_empty() {
                        return Ok(all_seen || recorded);
                    }
                    declared(&mount.path)
                };
                let unseen = fresh.unseen_mount(path, &planned, &held, known, declared);
                if let Some(reason) = unseen.map_err(|reason| unknown(path, reason))? {
                    return Err(unknown(path, reason));
                }
                if differ_in_depth(&new, &old) {
                    let reason = format!(
                        "sandbox.extra_run_args changes whether a bind over it brings \
                         the mounts below, and AoE cannot tell whether that changes the file; \
                         undo that, or {RECREATE}"
                    );
                    return Err(unknown(path, reason));
                }
                if open || linked {
                    let reason = format!(
                        "a bind over it changes, and AoE cannot see the files the container \
                         runtime binds, so it cannot tell whether the file changes; undo that, \
                         or {RECREATE}"
                    );
                    return Err(unknown(path, reason));
                }
                differs = Some(path);
            }
        }
        if let Some(name) = differs {
            fresh.check_env_files(name)?;
        }
        Ok(differs.is_none())
    }

    /// The record of a container about to be created from this config, or `None` when no
    /// provider input is declared or AoE cannot read the arguments. A source AoE sees but
    /// cannot read counts as one. `mounts_of` and `forwards_proxies` are as for
    /// [`Self::provider_inputs_match`].
    pub(super) fn sources_at_create(
        &self,
        kind: RuntimeKind,
        mounts_of: impl Fn(&str) -> Result<Vec<Mounted>>,
        forwards_proxies: impl Fn(bool) -> Option<bool>,
    ) -> Option<ProviderSources> {
        if self.provider_inputs.is_empty() {
            return None;
        }
        let fresh = FreshInputs::new(self, kind).ok()?;
        let mounts = fresh.mounts(self, mounts_of).ok()?;
        let inputs = &self.provider_inputs;
        let (paths, keys): (Vec<&String>, Vec<_>) =
            inputs.iter().partition(|name| name.starts_with('/'));
        let set = keys.into_iter().filter(|key| {
            let without_image = fresh.variable(key, || Ok(None), &forwards_proxies);
            !matches!(without_image, Ok(None))
        });
        let (mut mounted, mut binds) = (BTreeMap::new(), BTreeMap::new());
        for mount in &mounts {
            let over = |path: &&String| std::path::Path::new(path).starts_with(&mount.path);
            if paths.iter().any(over) {
                let path = mount.path.to_string_lossy().into_owned();
                // The last one at a path is the one the container gets.
                match mount.host() {
                    Some(source) => binds.insert(path.clone(), source_digests(source)),
                    None => binds.remove(&path),
                };
                mounted.insert(path, !mount.is_empty());
            }
        }
        Some(ProviderSources {
            inputs: inputs.clone(),
            set: set.cloned().collect(),
            mounted,
            binds,
        })
    }

    /// [`Self::provider_inputs_match`] for a Docker container created from `built`.
    #[cfg(test)]
    pub(crate) fn reuses_container_of(&self, built: &ContainerConfig) -> bool {
        let created = docker_env_args(&built.environment);
        let entries = created.target_env.iter().chain(&created.inherit);
        let env = entries
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        let sources = built.sources_at_create(RuntimeKind::Docker, |_| Ok(vec![]), |_| None);
        let names = || CreatedFor::Names(built.provider_inputs.clone());
        let matched = self.provider_inputs_match(
            RuntimeKind::Docker,
            sources.map_or_else(names, CreatedFor::Sources),
            || Ok(env),
            |_| Ok(FreshImage::default()),
            |_| {
                let mounts = built.volumes.iter().map(|v| {
                    let source = MountSource::Host(v.host_path.clone());
                    Mounted::new(&v.container_path, source, v.read_only)
                });
                Ok(mounts.collect())
            },
            |_| Some(false),
            || HostFiles::Same,
            |_| false,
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
    /// AoE set every one of them at the creation. `None` is an unknown, which keeps the
    /// container and refuses the launch.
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
            // 411a641a40 kept it: the path reads another file of the same volume.
            (Docker, "VOLUME", "KEY=1", "", "gcloud=/root/key", Some(false)),
            (Docker, "VOLUME", "KEY=1", "", "gcloud=/", Some(false)),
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
            let at = |mount: &str| {
                mount
                    .split_once('=')
                    .map_or("/root/key", |(_, at)| at)
                    .into()
            };
            let recorded = mounted.split_whitespace();
            let matched = plan.provider_inputs_match(
                kind,
                CreatedFor::Sources(ProviderSources {
                    inputs: ["KEY", "OLD", "/root/key"].map(String::from).into(),
                    set: ["KEY", "OLD"].map(String::from).into(),
                    mounted: recorded.map(|mount| (at(mount), mount != "ANON")).collect(),
                    binds: BTreeMap::new(),
                }),
                || list(env),
                |of| match image {
                    _ if of == ImageOf::Container => Ok(FreshImage::default()),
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
                || HostFiles::Same,
                |_| false,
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
            let names = CreatedFor::Names(names.iter().map(|name| name.to_string()).collect());
            let plan = ContainerConfig::default();
            let matched = plan.provider_inputs_match(
                Docker,
                names,
                failed,
                |_| Err(DockerError::InspectFailed(String::new())),
                |_| Err(DockerError::InspectFailed(String::new())),
                |_| None,
                || HostFiles::Same,
                |_| false,
            );
            matched.ok()
        };
        assert_eq!((unread(&["OLD"]), unread(&[])), (None, Some(true)));
        // A container without the label is compared on its own agent's names, if any.
        let unlabelled = crate::session::config::container_config::bundled_provider_inputs;
        assert!(unlabelled("codex").is_empty());
        assert!(unlabelled("work-claude:claude").contains("CLAUDE_CODE_USE_VERTEX"));
    }

    /// The runtime of each row adds something at every creation that no argument asks for,
    /// as Podman's `containers.conf` does. The container is refused while a new one may hold
    /// it too, and one that is replaced is not replaced again.
    #[test]
    fn what_a_runtime_adds_unseen_never_replaces_the_container_twice() {
        use RuntimeKind::{AppleContainer as Apple, Docker, Podman};
        let dir = tempfile::tempdir().unwrap();
        for file in ["a", "b", "key"] {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        let host = |file: &str| dir.path().join(file).to_string_lossy().into_owned();
        let deep = "-v gcloud:/root/key";
        let (bind, shallow) = (
            "--mount type=bind,src=@,dst=/root",
            "--mount type=bind,src=@,dst=/root,bind-nonrecursive",
        );
        let (same, replaced) = (Some(true), Some(false));
        let image_volume = "/root/key";
        let (parent, ignored) = ("-v gcloud:/root", "-v gcloud:/root --image-volume=ignore");
        let anonymous = "-v gcloud:/root --image-volume=anonymous";
        let (part, other_part) = (
            "--mount type=volume,src=gcloud,dst=/root,volume-subpath=x",
            "--mount type=volume,src=gcloud,dst=/root,volume-subpath=y",
        );
        let (driven, other_driven) = (
            "--mount type=volume,dst=/root,\"volume-opt=o=addr=1,ro\"",
            "--mount type=volume,dst=/root,\"volume-opt=o=addr=2,ro\"",
        );
        // (runtime, image env or volume with the updated image's after `>`, what the runtime
        // adds, extra_run_args at creation and at the launch, reused). Added: an `env` entry,
        // an `env_host` one after `^`, a mount as source=path, or `ignore` for
        // `image_volume_mode`.
        #[rustfmt::skip]
        let rows = [
            // 411a641a40 replaced each refused row on every launch.
            (Podman, "", "OLD=h", "", "", None),
            (Podman, "", "^OLD=h", "", "", None),
            (Podman, "OLD=i", "^OLD=h", "", "", None),
            (Podman, "", "^OLD=h", "--unsetenv OLD", "--unsetenv OLD", None),
            (Docker, "", "OLD=h", "", "", None),
            (Podman, "OLD=i", "OLD=h", "", "", same),
            (Podman, "", "OLD=h", "", "-e OLD=h", same),
            (Podman, "", "OLD=h", "", "-e OLD=x", replaced),
            (Podman, "", "OLD=h", "-e OLD=x", "", replaced),
            // The runtime also adds what is withdrawn: replaced once, then refused.
            (Podman, "", "OLD=h", "-e OLD=h", "", replaced),
            (Podman, "", "^OLD=h", "-e OLD=h", "--unsetenv OLD", replaced),
            (Podman, "OLD=i>", "OLD=i", "", "", replaced),
            (Podman, "", "b=/root/key", "-v @/b:/root/key", "", replaced),
            (Podman, "", "b=/root/key", "-v @/a:/root/key", "", replaced),
            (Podman, "", "", "-e OLD=x", "", replaced),
            (Podman, "", "", "-e OLD=x", "-e OLD=x", same),
            (Podman, "", "b=/root/key", "", "", None),
            (Podman, "", "b=/root/key", parent, parent, None),
            (Podman, "", "tmpfs=/root/key", parent, parent, None),
            // A volume `containers.conf` asks for without a name, and one it names so.
            (Podman, "", "anonymous=/root/key", "", "", same),
            (Podman, "", "anonymous=/root/key", parent, parent, None),
            (Podman, "", "made-up=/root/key", "", "", None),
            (Podman, "", "b=/root/key", "", "-v @/b:/root/key", same),
            (Podman, "", "b=/root/key", "", "-v @/a:/root/key", replaced),
            (Podman, "", "", parent, "", replaced),
            (Podman, "", "", parent, parent, same),
            (Podman, image_volume, "ignore", parent, parent, None),
            (Docker, image_volume, "ignore", parent, parent, None),
            (Podman, image_volume, "ignore", parent, ignored, same),
            (Podman, image_volume, "ignore", parent, "", replaced),
            (Podman, image_volume, "", parent, parent, same),
            // An image update is an ordinary change. 06acdd407c refused the Apple rows and the
            // added volume.
            (Apple, "OLD=i>OLD=j", "", "", "", replaced),
            (Apple, "OLD=i>", "", "", "", replaced),
            (Docker, "OLD=i>", "", "", "", replaced),
            (Podman, "OLD=i>OLD=j", "", "", "", replaced),
            (Podman, "OLD=i>OLD=j", "^OLD=h", "", "", None),
            // e6bc56225b replaced these, though the mode was unknown.
            (Podman, ">/root/key", "", parent, parent, None),
            (Podman, ">/root/key", "ignore", parent, parent, None),
            (Podman, ">/root/key", "", parent, "-v gcloud:/root --image-volume=tmpfs", None),
            (Podman, image_volume, "ignore", "-v gcloud:/root -v @/a:/root/key", parent, None),
            (Podman, ">/root/key", "ignore", parent, ignored, same),
            (Podman, ">/root/key", "", parent, anonymous, replaced),
            // What of a source the path gets. 411a641a40 kept every one of these.
            (Docker, "", "", deep, parent, replaced),
            (Podman, "", "", parent, deep, replaced),
            (Docker, "", "", deep, deep, same),
            (Docker, "", "", bind, bind, same),
            (Docker, "", "", bind, shallow, None),
            (Docker, "", "", shallow, bind, None),
            // e6bc56225b refused these unchanged mounts.
            (Docker, "", "", shallow, shallow, same),
            (Docker, "", "", part, part, same),
            (Podman, "", "", part, part, same),
            (Docker, "", "", driven, driven, same),
            (Docker, "", "", part, other_part, replaced),
            (Docker, "", "", part, parent, replaced),
            (Docker, "", "", driven, other_driven, replaced),
            (Podman, "", "", "-v @/a:/root/key:O", "", replaced),
            // It replaced this one too.
            (Podman, "", "", parent, "-v gcloud:/root:ro", replaced),
        ];
        let plan = |args: &str| {
            let args = args.replace('@', &host(""));
            let mut plan = ContainerConfig {
                provider_inputs: ["OLD", "/root/key"].map(String::from).into(),
                ..Default::default()
            };
            plan.run_policy.extra_run_args = args.split_whitespace().map(String::from).collect();
            plan
        };
        let no_other = |_: &str| -> Result<Vec<Mounted>> { unreachable!() };
        for row in rows {
            let (kind, image, added, created, launched, reused) = row;
            let (old_image, new_image) = image.split_once('>').unwrap_or((image, image));
            let list = |on: bool, entry: &str| {
                let entry = Some(entry.to_string()).filter(|entry| on && !entry.is_empty());
                entry.into_iter().collect::<Vec<_>>()
            };
            let fresh_image = |image: &str| FreshImage {
                env: list(!image.starts_with('/'), image),
                volumes: list(image.starts_with('/'), image),
            };
            let contents = |args: &str, image| {
                let plan = plan(args);
                let fresh = FreshInputs::new(&plan, kind).unwrap();
                let (mount, env_host) = (added.split_once("=/"), added.strip_prefix('^'));
                // Later entries win, and the last mount of a path.
                let mut env = list(mount.is_none() && env_host.is_none(), added);
                env.extend(fresh_image(image).env);
                env.extend(env_host.map(String::from));
                let set = fresh.variable("OLD", || Ok(None), |_| None).unwrap();
                env.extend(set.map(|value| format!("OLD={value}")));
                let mut mounts = Vec::new();
                if let Some((source, path)) = mount {
                    let source = match source {
                        "tmpfs" => MountSource::Empty,
                        "anonymous" => MountSource::Named("a".repeat(64)),
                        "made-up" => MountSource::Named("b".repeat(64)),
                        file => MountSource::Host(host(file)),
                    };
                    mounts.push(Mounted::new(&format!("/{path}"), source, false));
                }
                mounts.extend(fresh.mounts(&plan, no_other).unwrap());
                // Podman does not report an overlay.
                mounts.retain(|mount| !matches!(mount.source, MountSource::Unknown(_)));
                if added != "ignore" {
                    let asked = mounts.len();
                    fresh.add_image_volumes(&mut mounts, &fresh_image(image));
                    for volume in &mut mounts[asked..] {
                        volume.source = MountSource::Named("f".repeat(64));
                    }
                }
                (env, mounts)
            };
            let create = |args: &str, image| {
                let sources = plan(args).sources_at_create(kind, no_other, |_| None);
                let label = serde_json::to_string(&sources.unwrap()).unwrap();
                assert!(
                    !label.contains(&host("")) && !label.contains("OLD="),
                    "{label}"
                );
                let (env, mounts) = contents(args, image);
                (label, env, mounts)
            };
            let launch = |created, image| {
                let (label, env, mounts): (String, Vec<String>, Vec<Mounted>) = created;
                let matched = plan(launched).provider_inputs_match(
                    kind,
                    serde_json::from_str(&label).unwrap(),
                    || Ok(env),
                    |of| match of {
                        ImageOf::Container => Ok(fresh_image(image)),
                        ImageOf::Replacement => Ok(fresh_image(new_image)),
                    },
                    |_| Ok(mounts.clone()),
                    |_| None,
                    || HostFiles::Same,
                    |name| name.starts_with('a'),
                );
                if let Err(error) = &matched {
                    assert!(matches!(error, DockerError::ProviderInputUnknown { .. }));
                    assert!(!error.to_string().contains("OLD="), "{error}");
                }
                matched.ok()
            };
            let first = launch(create(created, old_image), old_image);
            assert_eq!(first, reused, "{row:?}");
            let again = launch(create(launched, new_image), new_image);
            assert_ne!(again, replaced, "{row:?} again");
        }
        // The container's own image cannot be read: the error says so without the runtime's
        // output, and blames nothing else.
        for (kind, args) in [(Docker, ""), (Podman, ""), (Docker, parent)] {
            let plan = plan(args);
            let sources = plan.sources_at_create(kind, no_other, |_| None).unwrap();
            let matched = plan.provider_inputs_match(
                kind,
                CreatedFor::Sources(sources),
                || {
                    Ok(if args.is_empty() {
                        vec!["OLD=i".into()]
                    } else {
                        vec![]
                    })
                },
                |of| match of {
                    ImageOf::Container => Err(DockerError::InspectFailed("gone".into())),
                    ImageOf::Replacement => Ok(FreshImage {
                        env: Vec::new(),
                        volumes: vec![image_volume.into()],
                    }),
                },
                |_| {
                    let gcloud = MountSource::Named("gcloud".into());
                    let mount = (!args.is_empty()).then(|| Mounted::new("/root", gcloud, false));
                    Ok(mount.into_iter().collect())
                },
                |_| None,
                || HostFiles::Same,
                |_| false,
            );
            let error = matched.unwrap_err().to_string();
            assert!(
                error.contains("image the container was created from")
                    && !error.contains("gone")
                    && !error.contains("containers.conf"),
                "{error}"
            );
        }
        // A label from before the record lists names alone.
        for (kind, reused) in [(Podman, None), (Docker, replaced), (Apple, replaced)] {
            let matched = plan("").provider_inputs_match(
                kind,
                serde_json::from_str(r#"["OLD"]"#).unwrap(),
                || Ok(vec!["OLD=x".into()]),
                |_| Ok(FreshImage::default()),
                |_| Ok(Vec::new()),
                |_| None,
                || HostFiles::Same,
                |_| false,
            );
            assert_eq!(matched.ok(), reused, "{kind:?}");
        }
    }

    /// Neither a volume's name nor a file missing on this machine tells what a mount brings.
    #[test]
    fn a_mount_is_told_by_its_source_not_its_name_or_a_local_file() {
        use HostFiles::{Same, Shared, SharedHome, Unseen};
        use RuntimeKind::{AppleContainer as Apple, Docker, Podman};
        // `SharedHome` needs files outside the home directory, where `TMPDIR` may be.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        for file in ["a/key", "b/key", "empty/other", "void/other"] {
            let file = dir.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        std::os::unix::fs::symlink(dir.path().join("a"), dir.path().join("link")).unwrap();
        let (same, replaced) = (Some(true), Some(false));
        let (hex, uuid) = ("e".repeat(64), "6f9619ff-8b86-4011-b42d-00c04fc964ff");
        let (named, anonymous) = ("-v HEX:/root/key", "-v /root/key");
        // (runtime, files, extra_run_args at creation and at the launch, reused); `OTHER` is
        // a container with a volume of a made-up name at /root/key.
        #[rustfmt::skip]
        let rows = [
            // 03617d074c kept every one of these withdrawn volumes.
            (Docker, Same, named, "", replaced),
            (Podman, Same, named, "", replaced),
            (Apple, Same, "-v UUID:/root/key", "", replaced),
            (Docker, Same, "-v UUID:/root/key", "", replaced),
            (Docker, Same, named, anonymous, replaced),
            (Docker, Same, named, named, same),
            (Docker, Same, anonymous, "", same),
            (Podman, Same, anonymous, "", same),
            (Apple, Same, anonymous, "", same),
            (Docker, Same, anonymous, anonymous, same),
            // Docker lets the other container's volume win, Podman the argument.
            (Docker, Same, "--volumes-from OTHER -v /root/key", "--volumes-from OTHER -v /root/key", same),
            (Podman, Same, "--volumes-from OTHER -v /root/key", "--volumes-from OTHER -v /root/key", same),
            (Docker, Same, "--volumes-from OTHER", "", replaced),
            // 03617d074c kept these for want of the file on this machine.
            (Docker, Unseen, "-v /none/a:/root", "-v /none/b:/root", None),
            (Podman, Unseen, "-v /none/a:/root", "-v /none/b:/root", None),
            (Docker, Shared, "-v /none/a:/root", "-v /none/b:/root", None),
            (Docker, Unseen, "-v /none/a:/root", "", None),
            (Docker, Unseen, "", "-v /none/a:/root", None),
            (Docker, Unseen, "-v @/empty:/root", "-v @/void:/root", None),
            // What this machine holds at the same paths decides nothing either.
            (Docker, Unseen, "-v @/a:/root", "-v @/b:/root", None),
            (Docker, Unseen, "-v @/a/key:/root/key", "-v @/link/key:/root/key", None),
            (Docker, Unseen, "-v /none/a:/root", "-v /none/a:/root", same),
            (Docker, Unseen, "-v /none/a:/root/key", "-v /none/b:/root/key", replaced),
            (Docker, Unseen, "-v /none/a:/root", "-v /none/b:/root/key", replaced),
            // An engine that reads these files is told by them.
            (Docker, Same, "-v @/a:/root", "-v @/b:/root", replaced),
            (Docker, Same, "-v @/a:/root", "-v @/link:/root", same),
            (Docker, Same, "-v @/empty:/root", "-v @/void:/root", same),
            (Docker, Same, "-v @/empty:/root", "", same),
            (Docker, Shared, "-v @/empty:/root", "-v @/void:/root", same),
            (Docker, Shared, "-v @/a:/root", "-v @/b:/root", replaced),
            // Not below the home directory.
            (Docker, SharedHome, "-v @/a:/root", "-v @/b:/root", None),
            (Docker, Same, "-v @/gone:/root", "", same),
            (Docker, Same, "", "-v /dev/null:/root", same),
        ];
        let other = |_: &str| {
            let volume = MountSource::Named("d".repeat(64));
            Ok(vec![Mounted::new("/root/key", volume, false)])
        };
        for row in rows {
            let (kind, files, created, launched, reused) = row;
            let plan = |args: &str| {
                let args = args.replace("HEX", &hex).replace("UUID", uuid);
                let args = args.replace('@', &dir.path().to_string_lossy());
                let mut plan = ContainerConfig {
                    provider_inputs: ["/root/key".to_string()].into(),
                    ..Default::default()
                };
                plan.run_policy.extra_run_args =
                    args.split_whitespace().map(String::from).collect();
                plan
            };
            let launch = |created: &str| {
                let created = plan(created);
                let sources = created.sources_at_create(kind, other, |_| None).unwrap();
                let fresh = FreshInputs::new(&created, kind).unwrap();
                let mut held = fresh.mounts(&created, other).unwrap();
                for mount in held.iter_mut().filter(|mount| mount.is_empty()) {
                    let made_up = if kind == Apple {
                        "0".repeat(36)
                    } else {
                        "f".repeat(64)
                    };
                    mount.source = MountSource::Named(made_up);
                }
                let matched = plan(launched).provider_inputs_match(
                    kind,
                    CreatedFor::Sources(sources),
                    || Ok(vec![]),
                    |_| Ok(FreshImage::default()),
                    |of| of.map_or_else(|| Ok(held.clone()), other),
                    |_| None,
                    || files,
                    |_| false,
                );
                matched.ok()
            };
            assert_eq!(launch(created), reused, "{row:?}");
            assert_eq!(launch(launched), same, "{row:?} again");
        }
    }

    /// Docker Desktop and Rancher Desktop report a path of their own for a bind of a WSL
    /// distribution, Rancher Desktop another one for every container.
    #[test]
    fn an_engines_own_path_for_a_bind_does_not_make_it_another_one() {
        use HostFiles::{Same, Shared, SharedHome, Unseen};
        let dir = tempfile::tempdir().unwrap();
        for file in ["a", "b", "key"] {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        std::os::unix::fs::symlink(dir.path().join("a"), dir.path().join("fixed")).unwrap();
        let relink = |file: &str| {
            let link = dir.path().join("link");
            _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(dir.path().join(file), link).unwrap();
        };
        let desktop = "/run/desktop/mnt/host/wsl/docker-desktop-bind-mounts/Ubuntu/1f";
        let drive = "/run/desktop/mnt/host/c/Users/me/a";
        let rancher = "/mnt/wsl/rancher-desktop/run/docker-mounts/6f9619ff";
        let (a, b, parent) = ("a=/root/key", "b=/root/key", "=/root");
        let (link, fixed) = ("link=/root/key", "fixed=/root/key");
        let linked_parent = "link=/root";
        let (same, replaced) = (Some(true), Some(false));
        // (files, reported source with @ for the directory, whether the container has a record,
        // the bind at creation and at the launch, reused); `link` leads to `a` at the creation
        // and to `b` at the launch.
        let rows = [
            // 680f284dbf replaced the unchanged ones on every launch, or refused the parent.
            (Same, desktop, true, a, a, same),
            (Same, drive, true, a, a, same),
            (Same, rancher, true, a, a, same),
            (Shared, "/vm/a", true, a, a, same),
            (Unseen, "/vm/a", true, a, a, same),
            (Same, desktop, true, parent, parent, same),
            (Same, desktop, true, a, b, replaced),
            (Same, desktop, true, a, "", replaced),
            (Same, desktop, true, parent, "", None),
            (Same, desktop, false, a, a, same),
            (Same, rancher, false, a, a, same),
            // Without a record such a source shows no change, unlike any other.
            (Same, desktop, false, a, b, same),
            (Unseen, "/srv/a", false, a, b, replaced),
            (Shared, "/srv/a", false, a, b, replaced),
            (SharedHome, "@/a", false, a, b, replaced),
            // d2771844ff kept these: an engine can report the file a link led to.
            (Same, "@/a", true, link, link, replaced),
            (Shared, "/srv/a", true, link, link, replaced),
            (Same, desktop, true, link, link, replaced),
            // 663dc9055a kept these: native Docker reports the link itself.
            (Same, "@/link", true, link, link, replaced),
            (Same, "@/link", true, link, b, replaced),
            (Same, "@/link", true, linked_parent, linked_parent, None),
            (Same, "@/fixed", true, fixed, fixed, same),
            // Naming the file the link led to is no change, and a remote engine reads other links.
            (Same, "@/a", true, link, a, same),
            (Unseen, "@/link", true, link, link, same),
        ];
        for row in rows {
            let (files, reported, record, created, launched, reused) = row;
            let reported = reported.replace('@', &dir.path().to_string_lossy());
            relink("a");
            let plan = |bind: &str| ContainerConfig {
                provider_inputs: ["/root/key".to_string()].into(),
                volumes: Vec::from_iter(bind.split_once('=').map(|(file, path)| VolumeMount {
                    host_path: dir.path().join(file).to_string_lossy().into_owned(),
                    container_path: path.into(),
                    read_only: true,
                })),
                ..Default::default()
            };
            let launch = |created: &str, record: bool| {
                let created = plan(created);
                let no_other = |_: &str| Ok(Vec::new());
                let sources = created.sources_at_create(RuntimeKind::Docker, no_other, |_| None);
                let names = CreatedFor::Names(created.provider_inputs.clone());
                let sources = sources.filter(|_| record);
                relink("b");
                let matched = plan(launched).provider_inputs_match(
                    RuntimeKind::Docker,
                    sources.map_or(names, CreatedFor::Sources),
                    || Ok(vec![]),
                    |_| Ok(FreshImage::default()),
                    |_| {
                        let source = || MountSource::Host(reported.clone());
                        let binds = created.volumes.iter();
                        let binds = binds.map(|v| Mounted::new(&v.container_path, source(), true));
                        Ok(binds.collect())
                    },
                    |_| None,
                    || files,
                    |_| false,
                );
                matched.ok()
            };
            assert_eq!(launch(created, record), reused, "{row:?}");
            assert_eq!(launch(launched, true), same, "{row:?} again");
        }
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
