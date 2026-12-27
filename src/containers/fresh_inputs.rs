//! What a new container would get for one variable or container path: AoE's own arguments,
//! `sandbox.extra_run_args` and the image, combined the way each runtime combines them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::container_interface::{docker_env_args, ContainerConfig, RuntimeEnvArgs, RECREATE};
use super::error::{DockerError, Result};
use super::runtime::RuntimeKind;
use crate::git::template::lexical_normalize;

/// The `run` flags that take no following argument, over all three runtimes.
const BOOLEAN_FLAGS: &[&str] = &[
    "debug",
    "detach",
    "disable-content-trust",
    "env-host",
    "help",
    "http-proxy",
    "init",
    "interactive",
    "no-dns",
    "no-healthcheck",
    "no-hostname",
    "no-hosts",
    "oom-kill-disable",
    "passwd",
    "privileged",
    "publish-all",
    "quiet",
    "read-only",
    "read-only-tmpfs",
    "remove",
    "replace",
    "rm",
    "rmi",
    "rootfs",
    "rosetta",
    "sig-proxy",
    "ssh",
    "tls-verify",
    "tty",
    "unsetenv-all",
    "use-api-socket",
    "virtualization",
];
const BOOLEAN_SHORT_FLAGS: &str = "ditPq";

/// The flags read here, as an argument starts when it holds one.
const READ_FLAGS: &[&str] = &[
    "-e",
    "-v",
    "--env",
    "--mount",
    "--secret",
    "--tmpfs",
    "--unsetenv",
    "--volume",
];

/// The variables Docker sets from its client configuration, in upper and lower case, with
/// their fields there. Podman forwards the host's own, except the last.
const PROXIES: &[(&str, &str)] = &[
    ("HTTP_PROXY", "httpProxy"),
    ("HTTPS_PROXY", "httpsProxy"),
    ("FTP_PROXY", "ftpProxy"),
    ("NO_PROXY", "noProxy"),
    ("ALL_PROXY", "allProxy"),
];

/// The field of [`PROXIES`] for `key`.
fn proxy_field(key: &str) -> Option<&'static str> {
    let named = PROXIES
        .iter()
        .find(|(name, _)| key == *name || key == name.to_ascii_lowercase());
    named.map(|(_, field)| *field)
}

/// `bufio.Scanner`'s limit, past which Docker and Podman refuse an env file.
const ENV_FILE_LINE_MAX: usize = 64 * 1024;

/// Why a source cannot be read. Never holds a variable's value.
type Unknown = String;

fn unknown(name: &str, reason: &str) -> DockerError {
    DockerError::ProviderInputUnknown {
        name: name.to_string(),
        reason: reason.to_string(),
    }
}

/// `args` as the runtimes read them, up to the first positional argument. `-e` and `-v`
/// are given their long names.
fn run_flags(args: &[String]) -> std::result::Result<Vec<(&str, &str)>, Unknown> {
    let mut flags = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if let Some(long) = arg.strip_prefix("--").filter(|long| !long.is_empty()) {
            let flag = match long.split_once('=') {
                Some(flag) => flag,
                None if BOOLEAN_FLAGS.contains(&long) => (long, "true"),
                None => {
                    let value = args.next().unwrap_or_default();
                    // A boolean flag newer than the list above would swallow it.
                    if !READ_FLAGS.contains(&arg)
                        && READ_FLAGS.iter().any(|flag| value.starts_with(flag))
                    {
                        return Err(format!(
                            "AoE cannot tell whether `{arg}` in sandbox.extra_run_args takes the \
                             argument after it; write `{arg}=<value>`"
                        ));
                    }
                    (long, value)
                }
            };
            flags.push(flag);
            continue;
        }
        let Some(cluster) = arg.strip_prefix('-').filter(|c| !c.starts_with('-')) else {
            break;
        };
        let letters = cluster.trim_start_matches(|c| BOOLEAN_SHORT_FLAGS.contains(c));
        let mut chars = letters.chars();
        let name = match chars.next() {
            None | Some('=') => continue,
            Some('e') => "env",
            Some('v') => "volume",
            Some(_) => "",
        };
        let value = match chars.as_str() {
            "" => args.next().unwrap_or_default(),
            rest => rest.strip_prefix('=').unwrap_or(rest),
        };
        flags.push((name, value));
    }
    Ok(flags)
}

/// The `field=value` list of a `--secret`, keys in lower case.
fn csv_fields(value: &str) -> impl Iterator<Item = (String, &str)> {
    value.split(',').map(key_value)
}

fn key_value(field: &str) -> (String, &str) {
    let (key, value) = field.split_once('=').unwrap_or((field, ""));
    (key.to_ascii_lowercase(), value)
}

/// The fields of a `--mount` as Go's `encoding/csv` reads them, or `None` when it would not.
fn csv_record(value: &str) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let mut rest = value;
    loop {
        let mut field = String::new();
        if let Some(mut quoted) = rest.strip_prefix('"') {
            loop {
                let (text, after) = quoted.split_once('"')?;
                field.push_str(text);
                match after.strip_prefix('"') {
                    Some(after) => {
                        field.push('"');
                        quoted = after;
                    }
                    None => {
                        rest = after;
                        break;
                    }
                }
            }
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            field.push_str(&rest[..end]);
            rest = &rest[end..];
            if field.contains('"') {
                return None;
            }
        }
        fields.push(field);
        if rest.is_empty() {
            return Some(fields);
        }
        rest = rest.strip_prefix(',')?;
    }
}

fn is_on(value: &str) -> bool {
    !matches!(
        value.to_ascii_lowercase().as_str(),
        "false" | "f" | "0" | "no"
    )
}

/// The entries of the env file at `path`, or why the runtime would refuse it or AoE cannot
/// read it. The entries are secrets: keep them in memory.
fn env_file(path: &str, kind: RuntimeKind) -> std::result::Result<Vec<String>, Unknown> {
    // Shown to remote clients, so without the directory.
    let name = Path::new(path).file_name().unwrap_or_default();
    let refused = |why: &str| {
        format!("the env file {name:?} in sandbox.extra_run_args {why}; fix the file or remove the argument")
    };
    // A FIFO or an open descriptor would be consumed here and be empty for the runtime.
    let regular = std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
        && !["/dev/", "/proc/"].iter().any(|dir| path.starts_with(dir));
    if !regular {
        return Err(refused("is missing or is not a regular file"));
    }
    let text =
        std::fs::read(path).map_err(|error| refused(&format!("is not readable ({error})")))?;
    let text = String::from_utf8(text).map_err(|_| refused("is not UTF-8"))?;
    let (podman, apple) = (
        kind == RuntimeKind::Podman,
        kind == RuntimeKind::AppleContainer,
    );
    let text = match text.strip_prefix('\u{feff}') {
        Some(rest) if !podman => rest,
        _ => &text,
    };
    let ends_line = |c: char| {
        c == '\n'
            || apple
                && matches!(
                    c,
                    '\u{b}' | '\u{c}' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'
                )
    };
    let mut entries = Vec::new();
    for (index, line) in text.split(ends_line).enumerate() {
        let too_long = !apple && line.len() >= ENV_FILE_LINE_MAX;
        let line = line.strip_suffix('\r').unwrap_or(line);
        let entry = if podman {
            line.trim_start_matches([' ', '\t'])
        } else {
            line.trim_start()
        };
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        let key = entry.split('=').next().unwrap_or_default();
        if too_long || key.is_empty() || !podman && key.contains([' ', '\t']) {
            return Err(refused(&format!(
                "has an entry the runtime refuses on line {}",
                index + 1
            )));
        }
        entries.push(entry.to_string());
    }
    Ok(entries)
}

/// What an image brings into a container created from it.
#[derive(Default)]
pub(super) struct FreshImage {
    /// Its `KEY=value` list.
    pub env: Vec<String>,
    /// The paths it declares as volumes.
    pub volumes: Vec<String>,
}

/// What a mount puts at its container path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MountSource {
    /// A host path.
    Host(String),
    /// A host directory without what the host has mounted below it.
    Shallow(String),
    /// A named volume, or another mount kind by what identifies it.
    Named(String),
    /// Nothing from outside the container: a tmpfs, or an anonymous volume. A runtime reports
    /// that one as `Named`, under a name it made up (see [`Mounted::may_be_anonymous`]).
    Empty,
    Unknown(Unknown),
}

/// Which of the plan's sources adds a mount. Podman's `containers.conf` volumes give way
/// only to the first at the same path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MountOrigin {
    Argument,
    VolumesFrom,
    Image,
}

#[derive(Clone, Debug)]
pub(super) struct Mounted {
    pub path: PathBuf,
    pub source: MountSource,
    pub read_only: bool,
    /// The part of a volume that is mounted, empty for all of it.
    pub within: PathBuf,
    /// Means nothing for a mount read from a container.
    origin: MountOrigin,
}

impl Mounted {
    pub(super) fn new(path: &str, source: MountSource, read_only: bool) -> Self {
        Self {
            path: lexical_normalize(Path::new(path)),
            source,
            read_only,
            within: PathBuf::new(),
            origin: MountOrigin::Argument,
        }
    }

    fn depth(&self) -> usize {
        self.path.components().count()
    }

    /// The rest of `path` under this mount.
    fn below<'p>(&self, path: &'p str) -> &'p Path {
        let below = Path::new(path).strip_prefix(&self.path);
        below.unwrap_or(Path::new(""))
    }

    /// The source of a bind.
    pub(super) fn host(&self) -> Option<&str> {
        match &self.source {
            MountSource::Host(path) | MountSource::Shallow(path) => Some(path),
            _ => None,
        }
    }

    /// Makes the source of a bind `path`.
    pub(super) fn set_host(&mut self, path: &str) {
        if let MountSource::Host(host) | MountSource::Shallow(host) = &mut self.source {
            *host = path.to_string();
        }
    }

    /// Whether nothing from outside the container is here.
    pub(super) fn is_empty(&self) -> bool {
        self.source == MountSource::Empty
    }

    /// Whether a mount read from a container has a name like those the runtime makes up for an
    /// anonymous volume: 64 hex digits on Docker and Podman, a UUID on Apple Container. A user
    /// can give a volume such a name too, so this alone settles nothing.
    pub(super) fn may_be_anonymous(&self) -> bool {
        let MountSource::Named(name) = &self.source else {
            return false;
        };
        matches!(name.len(), 64 | 36) && name.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    }

    fn same_source(&self, other: &Self) -> bool {
        let resolved = |mount: &Self| match &mount.source {
            MountSource::Host(path) => MountSource::Host(canonical(Path::new(path))),
            other => other.clone(),
        };
        self.read_only == other.read_only
            && self.within == other.within
            && resolved(self) == resolved(other)
    }
}

/// The file a bind reads, however its source is spelled. A path that is not on this machine
/// is cleaned, as the runtime reports it.
fn canonical(path: &Path) -> String {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path));
    path.to_string_lossy().into_owned()
}

/// What a path gets: the file or volume, the path inside the volume, and whether it is
/// read-only.
pub(super) type Delivered = Option<(MountSource, PathBuf, bool)>;

/// How far this machine's files are those a runtime binds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HostFiles {
    /// The runtime reads the same files.
    Same,
    /// The runtime runs in a VM that shares some of them: what is here is there, and what is
    /// not may still be.
    Shared,
    /// As `Shared`, for a VM that shares only the home directory.
    SharedHome,
    /// Another machine's, or not known.
    Unseen,
}

/// The source of a bind that read a file AoE can no longer name. Never a file.
pub(super) const UNKNOWN_SOURCE: &str = "/dev/null/unknown";

impl HostFiles {
    /// Whether the bind source `root` names the same file for the runtime as here.
    pub(super) fn include(self, root: &str) -> bool {
        !is_staged(root)
            && root != UNKNOWN_SOURCE
            && match self {
                Self::Same => true,
                Self::Shared => Path::new(root).exists(),
                Self::SharedHome => Path::new(root).exists() && in_home(root),
                Self::Unseen => false,
            }
    }
}

/// Whether an engine made up the bind source `root`: Docker Desktop's VM names files this way, a
/// Windows drive's too, and it and Rancher Desktop stage each bind of a WSL distribution at a path
/// of their own, which is not always mounted or readable, whatever the socket looks like.
pub(super) fn is_staged(root: &str) -> bool {
    root.starts_with("/run/desktop/mnt/host/")
        || root.contains("/docker-desktop-bind-mounts/")
        || root.contains("/rancher-desktop/run/docker-mounts/")
}

/// Whether `path` is below the home directory, both as written and with links followed.
fn in_home(path: &str) -> bool {
    dirs::home_dir().is_some_and(|home| {
        let file = canonical(Path::new(path));
        Path::new(path).starts_with(&home) && Path::new(&file).starts_with(canonical(&home))
    })
}

/// What a container's record keeps of the bind source AoE asked for: digests of the file it
/// leads to here, so a link that leads elsewhere since is another source, and of the path.
pub(super) fn source_digests(source: &str) -> [String; 2] {
    use sha2::{Digest, Sha256};
    let path = lexical_normalize(Path::new(source));
    [leads_to(&path), path].map(|path| {
        let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    })
}

/// `path` with links followed as far as it exists, so creating it later changes nothing.
fn leads_to(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => leads_to(parent).join(name),
        _ => path.to_path_buf(),
    })
}

/// Whether the two hold the same file, one of them through a bind without the mounts below
/// it: what the host has mounted there decides whether they read the same.
pub(super) fn differ_in_depth(planned: &Delivered, held: &Delivered) -> bool {
    use MountSource::{Host, Shallow};
    match (planned, held) {
        (Some((Host(a), _, new)), Some((Shallow(b), _, old)))
        | (Some((Shallow(a), _, new)), Some((Host(b), _, old))) => a == b && new == old,
        _ => false,
    }
}

/// The part of a volume a `--mount` or an inspect names.
pub(super) fn subpath(value: &str) -> PathBuf {
    let path = lexical_normalize(&Path::new("/").join(value.trim_start_matches('/')));
    path.strip_prefix("/").unwrap_or(&path).to_path_buf()
}

/// An unnamed volume by the driver and options that fill it, or `None` when it starts empty.
/// Options can hold a password: keep it in memory.
pub(super) fn driven_volume(
    driver: &str,
    options: &BTreeMap<String, String>,
) -> Option<MountSource> {
    let empty = options.is_empty() && matches!(driver, "" | "local");
    // No volume's name holds a space.
    (!empty).then(|| MountSource::Named(format!("driver {driver} {options:?}")))
}

/// The deepest mount over `path`.
pub(super) fn covering<'m>(mounts: &'m [Mounted], path: &str) -> Option<&'m Mounted> {
    let over = mounts
        .iter()
        .filter(|m| Path::new(path).starts_with(&m.path));
    over.max_by_key(|mount| mount.depth())
}

/// What `mounts` deliver at `path`, through the deepest mount over it, by the names the runtime
/// knows sources by. A mount below `path` is not looked at.
pub(super) fn delivered(mounts: &[Mounted], path: &str) -> std::result::Result<Delivered, Unknown> {
    let Some(mount) = covering(mounts, path) else {
        return Ok(None);
    };
    let below = mount.below(path);
    let on_host = |host: &str| {
        let file = lexical_normalize(&Path::new(host).join(below));
        file.to_string_lossy().into_owned()
    };
    let source = match &mount.source {
        MountSource::Empty => return Ok(None),
        MountSource::Unknown(reason) => return Err(reason.clone()),
        MountSource::Shallow(host) if !below.as_os_str().is_empty() => {
            MountSource::Shallow(on_host(host))
        }
        MountSource::Host(host) | MountSource::Shallow(host) => MountSource::Host(on_host(host)),
        MountSource::Named(name) => {
            let source = MountSource::Named(name.clone());
            return Ok(Some((source, mount.within.join(below), mount.read_only)));
        }
    };
    Ok(Some((source, PathBuf::new(), mount.read_only)))
}

/// `delivered`, which `mounts` gave for `path`, as far as this machine's files tell: a file a
/// bind of its parent does not hold is nothing, and links are followed. Also whether they
/// leave open that there is such a file.
pub(super) fn seen(
    delivered: &Delivered,
    mounts: &[Mounted],
    path: &str,
    files: HostFiles,
) -> (Delivered, bool) {
    use MountSource::{Host, Shallow};
    let named = || delivered.clone();
    let Some((source @ (Host(file) | Shallow(file)), within, read_only)) = delivered else {
        return (named(), false);
    };
    let Some(mount) = covering(mounts, path) else {
        return (named(), false);
    };
    let whole = mount.below(path).as_os_str().is_empty();
    if !mount.host().is_some_and(|root| files.include(root)) {
        return (named(), !whole);
    }
    if !whole {
        use std::io::ErrorKind::NotADirectory;
        match Path::new(file).try_exists() {
            Ok(true) => {}
            Ok(false) => return (None, false),
            Err(error) if error.kind() == NotADirectory => return (None, false),
            Err(_) => return (named(), true),
        }
        if files == HostFiles::SharedHome && !in_home(file) {
            return (named(), true);
        }
    }
    let file = canonical(Path::new(file));
    let source = match source {
        Shallow(_) => Shallow(file),
        _ => Host(file),
    };
    (Some((source, within.clone(), *read_only)), false)
}

/// Whether two binds that differ by name lead to the same file here, which says nothing about
/// a runtime that reads other files.
pub(super) fn same_file_here(planned: &Delivered, held: &Delivered) -> bool {
    use MountSource::Host;
    match (planned, held) {
        (Some((Host(a), _, new)), Some((Host(b), _, old))) => {
            new == old && canonical(Path::new(a)) == canonical(Path::new(b))
        }
        _ => false,
    }
}

/// The source `-v`, a `--mount` bind or volume, or `extra_volumes` names.
fn volume_source(source: &str) -> MountSource {
    if source.is_empty() {
        return MountSource::Empty;
    }
    // No runtime accepts a `/` in a volume's name.
    if !source.contains('/') && !source.starts_with('.') {
        return MountSource::Named(source.to_string());
    }
    let path = std::path::absolute(source).unwrap_or_else(|_| source.into());
    MountSource::Host(path.to_string_lossy().into_owned())
}

fn bind_depth(source: MountSource, shallow: bool) -> MountSource {
    match source {
        MountSource::Host(path) if shallow => MountSource::Shallow(path),
        source => source,
    }
}

fn volume_mount(value: &str) -> Mounted {
    let mut parts = value.splitn(3, ':');
    let (first, second) = (parts.next().unwrap_or_default(), parts.next());
    let Some(path) = second else {
        return Mounted::new(first, MountSource::Empty, false);
    };
    let mut options = parts.next().unwrap_or_default().split(',');
    let shallow = options.clone().any(|option| option == "bind");
    let source = if options.clone().any(|option| option.starts_with('O')) {
        MountSource::Unknown(format!(
            "sandbox.extra_run_args mounts an overlay at {path:?}, which AoE cannot compare; remove it"
        ))
    } else {
        bind_depth(volume_source(first), shallow)
    };
    Mounted::new(path, source, options.any(|option| option == "ro"))
}

/// The mount of a `--mount`, or why it cannot be read.
fn flag_mount(value: &str, kind: RuntimeKind) -> Mounted {
    let podman = kind == RuntimeKind::Podman;
    let fields = match kind {
        RuntimeKind::AppleContainer if value.contains('"') => None,
        RuntimeKind::AppleContainer => Some(value.split(',').map(String::from).collect()),
        _ => csv_record(value),
    };
    let incomparable = |path: &str| {
        MountSource::Unknown(format!(
            "sandbox.extra_run_args has a `--mount` at {path:?} that AoE cannot compare; \
             use a plain bind or volume, or remove it"
        ))
    };
    let Some(fields): Option<Vec<String>> = fields else {
        // It can be anywhere.
        return Mounted::new("/", incomparable("/"), false);
    };
    let (mut kind_name, mut source, mut path, mut read_only) = (None, "", "/", false);
    let (mut shallow, mut within, mut driver) = (false, None, "");
    let mut options = BTreeMap::new();
    for (key, field) in fields.iter().map(|field| key_value(field)) {
        match key.as_str() {
            "type" => kind_name = Some(field),
            "src" | "source" => source = field,
            "dst" | "dest" | "destination" | "target" => path = field,
            "ro" | "readonly" => {
                read_only = kind == RuntimeKind::AppleContainer || is_on(field);
            }
            "rw" => read_only = !is_on(field),
            // Podman does not read its value.
            "bind-nonrecursive" => shallow = podman || is_on(field),
            "bind-recursive" => shallow = field == "disabled",
            "volume-subpath" | "subpath" => within = Some(subpath(field)),
            "volume-driver" => driver = field,
            "volume-opt" => {
                let (key, value) = field.split_once('=').unwrap_or((field, ""));
                options.insert(key.to_string(), value.to_string());
            }
            _ => {}
        }
    }
    let source = match (kind_name, volume_source(source)) {
        (Some("tmpfs"), _) => MountSource::Empty,
        // The options say what a new volume holds; a named one keeps what it has.
        (None | Some("volume"), MountSource::Empty) => match driven_volume(driver, &options) {
            // Podman does not report them.
            Some(_) if podman => incomparable(path),
            // A new volume has no part to mount.
            None if within.is_some() => incomparable(path),
            driven => driven.unwrap_or(MountSource::Empty),
        },
        (None | Some("volume"), named @ MountSource::Named(_)) => named,
        (None | Some("bind" | "virtiofs" | "volume"), source) if within.is_none() => {
            bind_depth(source, shallow)
        }
        _ => incomparable(path),
    };
    let mut mount = Mounted::new(path, source, read_only);
    mount.within = within.unwrap_or_default();
    mount
}

fn unseen_mount_reason(held: &Mounted) -> Unknown {
    format!(
        "the container has a mount at {:?} that AoE did not see a source for when it was created, \
         such as `volumes` or `mounts` in Podman's containers.conf, so a new one may have it too; \
         mount the file with sandbox.extra_volumes instead, or take the mount out of the \
         runtime's configuration and {RECREATE}",
        held.path
    )
}

/// The sources of a new container's variables and mounts.
pub(super) struct FreshInputs<'a> {
    kind: RuntimeKind,
    flags: Vec<(&'a str, &'a str)>,
    planned: RuntimeEnvArgs,
    /// Reads AoE's own environment.
    host_env: fn(&str) -> Option<std::ffi::OsString>,
    /// `sandbox.extra_run_args`' env files, in order.
    files: std::result::Result<Vec<Vec<String>>, Unknown>,
}

impl<'a> FreshInputs<'a> {
    pub(super) fn new(
        config: &'a ContainerConfig,
        kind: RuntimeKind,
    ) -> std::result::Result<Self, Unknown> {
        let flags = run_flags(&config.run_policy.extra_run_args)?;
        let files = flags.iter().filter(|(flag, _)| *flag == "env-file");
        let files = files.map(|(_, path)| env_file(path, kind)).collect();
        Ok(Self {
            kind,
            flags,
            planned: docker_env_args(&config.environment),
            host_env: |key| std::env::var_os(key),
            files,
        })
    }

    fn values(&self, flag: &'a str) -> impl DoubleEndedIterator<Item = &'a str> + '_ {
        let named = self.flags.iter().filter(move |(name, _)| *name == flag);
        named.map(|(_, value)| *value)
    }

    fn is_set(&self, flag: &'a str) -> bool {
        self.values(flag).next_back().is_some_and(is_on)
    }

    /// `key` in the environment the runtime's CLI is started with.
    fn host(&self, key: &str) -> Option<String> {
        let inherited = self.planned.inherit.iter().find(|(name, _)| name == key);
        inherited
            .map(|(_, value)| value.clone())
            .or_else(|| (self.host_env)(key).map(|value| value.to_string_lossy().into_owned()))
    }

    /// What an `-e` value or env-file entry says about `key`: nothing, or the value it
    /// sets, which is `None` for a bare name the host does not set.
    fn assigned(&self, entry: &str, key: &str) -> Option<Option<String>> {
        let podman = self.kind == RuntimeKind::Podman;
        let entry = if podman {
            entry.trim_start_matches([' ', '\t'])
        } else {
            entry
        };
        match entry.split_once('=') {
            Some((name, value)) => (name == key).then(|| Some(value.to_string())),
            None => {
                let prefix = entry.strip_suffix('*').filter(|_| podman);
                let named = prefix.map_or(entry == key, |prefix| key.starts_with(prefix));
                named.then(|| self.host(key))
            }
        }
    }

    /// The proxy Docker's client configuration sets for `key`.
    fn docker_proxy(&self, key: &str) -> std::result::Result<Option<String>, Unknown> {
        let Some(field) = proxy_field(key).filter(|_| self.kind == RuntimeKind::Docker) else {
            return Ok(None);
        };
        let set = |name| self.host(name).filter(|value| !value.is_empty());
        let directory = set("DOCKER_CONFIG").map(PathBuf::from).or_else(|| {
            let home = set("HOME").map(PathBuf::from).or_else(dirs::home_dir);
            home.map(|home| home.join(".docker"))
        });
        let path = directory.unwrap_or_default().join("config.json");
        let text = match std::fs::read(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            text => text.ok(),
        };
        let config = text.and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok());
        let way_out = "set it with `-e` in sandbox.extra_run_args";
        let Some(config) = config else {
            return Err(format!(
                "AoE cannot read Docker's config.json, whose proxies set it; {way_out}"
            ));
        };
        let proxy = |entry: Option<&serde_json::Value>| {
            let value = entry.and_then(|entry| entry.get(field)?.as_str());
            value.unwrap_or_default().to_string()
        };
        let Some(proxies) = config
            .get("proxies")
            .and_then(|proxies| proxies.as_object())
        else {
            return Ok(None);
        };
        let default = proxy(proxies.get("default"));
        // An entry for one daemon applies to it alone, and AoE does not know the address used.
        if proxies.values().any(|entry| proxy(Some(entry)) != default) {
            return Err(format!(
                "the proxies in Docker's config.json set it for some daemons only; {way_out}"
            ));
        }
        Ok(Some(default).filter(|value| !value.is_empty()))
    }

    /// The value a new container would hold for `key`.
    ///
    /// Highest first, wherever the arguments stand: a Podman secret; `-e`, AoE's before
    /// the user's; Docker's configured proxies; env files, AoE's before the user's;
    /// Podman's `--env-host` or forwarded proxies, `--unsetenv` and `--env-merge`; the
    /// image. Within a source the last entry wins.
    ///
    /// `forwards_proxies` tells whether Podman copies the host's proxies, given whether
    /// `--http-proxy` asks for it; `None` is unknown.
    pub(super) fn variable(
        &self,
        key: &str,
        image: impl FnOnce() -> Result<Option<String>>,
        forwards_proxies: impl FnOnce(bool) -> Option<bool>,
    ) -> Result<Option<String>> {
        let secret = self.values("secret").any(|secret| {
            let name = secret.split(',').next().unwrap_or_default();
            let (mut env, mut target) = (false, name);
            for (field, value) in csv_fields(secret) {
                match field.as_str() {
                    "type" => env = value == "env",
                    "target" => target = value,
                    _ => {}
                }
            }
            env && target == key
        });
        if secret {
            let reason =
                "a `--secret` in sandbox.extra_run_args sets it and the runtime hides its \
                          value; give the secret another target, or pass the variable another way";
            return Err(unknown(key, reason));
        }
        let own = |entries: &[(String, String)]| {
            let own = entries.iter().find(|(name, _)| name == key);
            own.map(|(_, value)| value.clone())
        };
        let mut argument = own(&self.planned.inherit).map(Some);
        for value in self.values("env") {
            match self.assigned(value, key) {
                // Docker takes the variable away; the others ignore the argument.
                Some(None) if self.kind != RuntimeKind::Docker => {}
                Some(set) => argument = Some(set),
                None => {}
            }
        }
        if let Some(Some(value)) = argument {
            return Ok(Some(value));
        }
        if argument.is_none() {
            let proxy = self
                .docker_proxy(key)
                .map_err(|reason| unknown(key, &reason))?;
            if proxy.is_some() {
                return Ok(proxy);
            }
        }
        let files = self.files.as_ref().map_err(|reason| unknown(key, reason))?;
        let mut value = own(&self.planned.target_env);
        for entry in files.iter().flatten() {
            if let Some(Some(set)) = self.assigned(entry, key) {
                value = Some(set);
            }
        }
        if argument.is_some() || value.is_some() {
            return Ok(value);
        }
        if self.kind != RuntimeKind::Podman {
            return image();
        }
        // These two outrank the flags below, which edit only what the image brings.
        if self.is_set("env-host") {
            if let Some(value) = self.host(key) {
                return Ok(Some(value));
            }
        } else if proxy_field(key).is_some_and(|field| field != "allProxy") {
            let asked = self.values("http-proxy").next_back().map(is_on);
            let forwarded = match asked {
                Some(false) => Some(false),
                _ => forwards_proxies(asked.is_some()),
            };
            match forwarded {
                None => {
                    let reason = "Podman may forward it from a host AoE cannot see; add \
                                  `--http-proxy=false` to sandbox.extra_run_args, or set it there \
                                  with `-e`";
                    return Err(unknown(key, reason));
                }
                Some(true) => {
                    if let Some(value) = self.host(key) {
                        return Ok(Some(value));
                    }
                }
                Some(false) => {}
            }
        }
        if self.is_set("unsetenv-all") || self.values("unsetenv").any(|name| name == key) {
            return Ok(None);
        }
        let mut merged = self.values("env-merge");
        if merged.any(|entry| entry.split('=').next() == Some(key)) {
            let reason =
                "an `--env-merge` in sandbox.extra_run_args builds it from the image; set \
                          it with `-e` instead";
            return Err(unknown(key, reason));
        }
        image()
    }

    /// Adds the volumes `image` declares to `mounts`, which take a path nothing else mounts.
    pub(super) fn add_image_volumes(&self, mounts: &mut Vec<Mounted>, image: &FreshImage) {
        let mode = self.values("image-volume").next_back();
        if mode.is_some_and(|mode| mode.eq_ignore_ascii_case("ignore")) {
            return;
        }
        for path in &image.volumes {
            let mut volume = Mounted::new(path, MountSource::Empty, false);
            volume.origin = MountOrigin::Image;
            if !mounts.iter().any(|mount| mount.path == volume.path) {
                mounts.push(volume);
            }
        }
    }

    /// Why a new container may hold at `path` what the existing one does, though the plan
    /// differs: a source AoE does not read is at work. `None` when a new one gets the plan.
    ///
    /// `known` tells whether a mount of the container came from a source AoE reads.
    /// `declared` tells whether the image the container was created from declares a volume.
    pub(super) fn unseen_mount(
        &self,
        path: &str,
        planned: &[Mounted],
        held: &[Mounted],
        known: impl FnOnce(&Mounted) -> std::result::Result<bool, Unknown>,
        declared: impl FnOnce(&Path) -> std::result::Result<bool, Unknown>,
    ) -> std::result::Result<Option<Unknown>, Unknown> {
        let (new, old) = (covering(planned, path), covering(held, path));
        let old_depth = old.map(Mounted::depth);
        if let Some(new) = new {
            let deeper = Some(new.depth()) > old_depth;
            // Podman does not report a `tmpfs` volume and rejects other values.
            let stated = self.values("image-volume").next_back();
            let stated = matches!(stated, Some("ignore" | "bind" | "anonymous"));
            if new.origin == MountOrigin::Image && !stated {
                // Docker always mounts the volume, so there only one the container lacks shows
                // that Podman answers for it.
                let podman = self.kind == RuntimeKind::Podman;
                if podman || deeper && declared(&new.path)? {
                    return Ok(Some(format!(
                        "the image declares a volume at {:?}, and `image_volume_mode` in \
                         Podman's containers.conf decides whether a new container mounts it; \
                         state the mode in sandbox.extra_run_args: `--image-volume=ignore` leaves \
                         your mount visible, `--image-volume=bind` puts an empty volume over it",
                        new.path
                    )));
                }
            }
            let level = Some(new.depth()) == old_depth;
            if deeper || level && new.origin == MountOrigin::Argument {
                return Ok(None);
            }
            if level && new.origin == MountOrigin::VolumesFrom {
                return Ok(old.map(unseen_mount_reason));
            }
        }
        match old {
            Some(old) if !known(old)? => Ok(Some(unseen_mount_reason(old))),
            _ => Ok(None),
        }
    }

    /// Whether the container has a mount over `path` that its runtime does not report, a
    /// Podman overlay or secret, and that the plan no longer has. `recorded` holds the paths
    /// of the mounts AoE asked for.
    pub(super) fn withdrew_unreported<'p>(
        path: &str,
        planned: &[Mounted],
        held: &[Mounted],
        recorded: impl Iterator<Item = &'p String>,
    ) -> bool {
        let over = recorded
            .map(Path::new)
            .filter(|at| Path::new(path).starts_with(at));
        let Some(deepest) = over.max_by_key(|at| at.components().count()) else {
            return false;
        };
        let held_depth = covering(held, path).map(Mounted::depth);
        Some(deepest.components().count()) > held_depth
            && !planned.iter().any(|mount| mount.path == deepest)
    }

    /// Fails when the runtime would refuse to create a container from these env files.
    pub(super) fn check_env_files(&self, name: &str) -> Result<()> {
        let files = self.files.as_ref().map(|_| ());
        files.map_err(|reason| unknown(name, reason))
    }

    /// The mounts a new container would have. `mounts_of` reads another container's, for
    /// `--volumes-from`.
    pub(super) fn mounts(
        &self,
        config: &ContainerConfig,
        mounts_of: impl Fn(&str) -> Result<Vec<Mounted>>,
    ) -> Result<Vec<Mounted>> {
        let apple = self.kind == RuntimeKind::AppleContainer;
        let mut mounts = Vec::new();
        for from in self.values("volumes-from") {
            let (container, mode) = from.split_once(':').unwrap_or((from, ""));
            let read_only = mode.split(',').any(|option| option == "ro");
            // Podman's mode replaces the other container's options.
            let replaces = self.kind == RuntimeKind::Podman && !mode.is_empty();
            for mut mount in mounts_of(container)? {
                mount.read_only = read_only || mount.read_only && !replaces;
                mount.origin = MountOrigin::VolumesFrom;
                let shallow = matches!(mount.source, MountSource::Shallow(_));
                if self.kind == RuntimeKind::Podman {
                    // Podman takes the whole volume over, and with a mode a plain bind.
                    mount.within = PathBuf::new();
                    if let (MountSource::Shallow(host), true) = (&mount.source, replaces) {
                        mount.source = MountSource::Host(host.clone());
                    }
                } else if shallow || !mount.within.as_os_str().is_empty() {
                    // Docker does not report these for the container that takes them over.
                    mount.source = MountSource::Unknown(format!(
                        "`--volumes-from` in sandbox.extra_run_args mounts a volume's subpath or \
                         a non-recursive bind at {:?}, which AoE cannot compare; remove it",
                        mount.path
                    ));
                }
                mounts.push(mount);
            }
        }
        let first_own = mounts.len();
        for volume in &config.volumes {
            // `extra_volumes` may name a volume.
            let source = volume_source(&volume.host_path);
            // Apple Container gets every bind of AoE's writable.
            let read_only = volume.read_only && !apple;
            mounts.push(Mounted::new(&volume.container_path, source, read_only));
        }
        // Docker makes no anonymous volume where `--volumes-from` already mounts one.
        let taken_over: Vec<_> = mounts[..first_own].iter().map(|m| m.path.clone()).collect();
        let yields = |anonymous: &Mounted| {
            self.kind == RuntimeKind::Docker && taken_over.contains(&anonymous.path)
        };
        for path in &config.anonymous_volumes {
            let anonymous = Mounted::new(path, MountSource::Empty, false);
            if !yields(&anonymous) {
                mounts.push(anonymous);
            }
        }
        for volume in &config.named_ignore_volumes {
            let source = if apple {
                MountSource::Empty
            } else {
                MountSource::Named(volume.volume_name.clone())
            };
            mounts.push(Mounted::new(&volume.container_path, source, false));
        }
        for (flag, value) in &self.flags {
            let mut mount = match *flag {
                "volume" => volume_mount(value),
                "mount" => flag_mount(value, self.kind),
                "tmpfs" => {
                    let path = value.split(':').next().unwrap_or_default();
                    Mounted::new(path, MountSource::Empty, false)
                }
                "secret" => {
                    let fields = || csv_fields(value);
                    if fields().any(|(field, value)| field == "type" && value == "env") {
                        continue;
                    }
                    let target = fields().find(|(field, _)| field == "target");
                    let Some((_, path)) = target.filter(|(_, path)| path.starts_with('/')) else {
                        continue;
                    };
                    let reason =
                        "a `--secret` in sandbox.extra_run_args mounts it and the runtime \
                                  hides which; give the secret another target";
                    Mounted::new(path, MountSource::Unknown(reason.into()), true)
                }
                _ => continue,
            };
            if *flag == "volume" && mount.is_empty() && yields(&mount) {
                continue;
            }
            let earlier = mounts[first_own..].iter().find(|m| m.path == mount.path);
            if let Some(earlier) = earlier.filter(|earlier| !earlier.same_source(&mount)) {
                // An anonymous volume gives way to any other mount of its path.
                if *flag == "volume" && mount.source == MountSource::Empty {
                    continue;
                }
                if earlier.source != MountSource::Empty {
                    mount.source = MountSource::Unknown(format!(
                        "sandbox.extra_run_args mounts {:?}, which another mount of the sandbox \
                         already takes; remove one of them",
                        mount.path
                    ));
                }
            }
            mounts.push(mount);
        }
        Ok(mounts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::container_interface::EnvEntry;

    /// A declared proxy no argument sets is what the runtime's own configuration adds.
    #[test]
    fn a_declared_proxy_counts_what_the_runtime_adds() {
        use RuntimeKind::{Docker, Podman};
        let dir = tempfile::tempdir().unwrap();
        let default = r#"{"proxies":{"default":{"httpProxy":"d"}}}"#;
        let per_host = r#"{"proxies":{"default":{"httpProxy":"d"},"tcp://x":{}}}"#;
        let value = |value: &str| Ok(Some(value.to_string()));
        // (runtime, Docker's config.json, extra_run_args, whether Podman forwards, the new
        // value; the host has `h` and the image `i`)
        let rows = [
            (Docker, "", "", None, value("i")),
            (Docker, "{}", "", None, value("i")),
            (Docker, default, "", None, value("d")),
            (Docker, default, "-e http_proxy=u", None, value("u")),
            (Docker, per_host, "", None, Err(())),
            (Docker, "{", "", None, Err(())),
            (Podman, default, "", Some(true), value("h")),
            (Podman, "", "--unsetenv http_proxy", Some(true), value("h")),
            (Podman, "", "", Some(false), value("i")),
            (Podman, "", "", None, Err(())),
            (Podman, "", "--http-proxy=false", None, value("i")),
        ];
        for (kind, text, args, forwards, expected) in rows {
            let path = dir.path().join("config.json");
            let _ = std::fs::remove_file(&path);
            if !text.is_empty() {
                std::fs::write(&path, text).unwrap();
            }
            let mut config = ContainerConfig::default();
            config.environment.push(EnvEntry::Inherit {
                key: "DOCKER_CONFIG".into(),
                value: dir.path().to_string_lossy().into_owned(),
            });
            config.run_policy.extra_run_args = args.split_whitespace().map(String::from).collect();
            let mut fresh = FreshInputs::new(&config, kind).unwrap();
            // As the process would hold it: AoE itself never passes a proxy with `-e`.
            fresh.host_env = |key| (key == "http_proxy").then(|| "h".into());
            let got = fresh.variable("http_proxy", || Ok(Some("i".into())), |_| forwards);
            assert_eq!(
                got.map_err(|_| ()),
                expected,
                "{kind:?} {text} {args} {forwards:?}"
            );
        }
    }
}
