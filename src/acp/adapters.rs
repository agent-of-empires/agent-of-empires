use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::acp::adapter_lock::{self, AdapterInputs, AdapterLockError};
use crate::acp::node::{NodeSource, ResolvedNode};
use crate::session::StorageFlock;

/// One pinned adapter: the binary npm installs, plus its embedded manifest
/// pair.
pub struct BundledAdapter {
    pub binary: &'static str,
    package_json: &'static [u8],
    package_lock: &'static [u8],
    /// In-tree sources written beside the manifest before `npm ci`, as
    /// `(relative path, bytes)`.
    sources: &'static [(&'static str, &'static [u8])],
    entry: Option<&'static str>,
    /// The user's own agent CLI the adapter drives in place of the copy its
    /// optional dependencies would bundle.
    agent_cli: Option<AgentCli>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCli {
    pub binary: Cow<'static, str>,
    /// The variable that points the adapter at the CLI.
    pub env: Cow<'static, str>,
    pub display_name: Cow<'static, str>,
}

/// An adapter a plugin declares, installed from the lock the plugin ships.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginAdapter {
    pub plugin_id: String,
    /// The plugin's install root, which holds `package_dir`.
    pub plugin_dir: PathBuf,
    /// The declaring ACP agent, so two agents of one plugin never share versions.
    pub agent_id: String,
    pub binary: String,
    /// The arguments the declaration passes `binary`, after any a command override adds.
    #[serde(default)]
    pub args: Vec<String>,
    pub upstream_package: String,
    pub upstream_pin: String,
    pub package_dir: String,
    pub agent_cli: Option<AgentCli>,
    /// The inputs digest the plugin's grant approved; `None` installs and runs nothing on the host.
    pub granted_digest: Option<String>,
}

/// Who installs an adapter, and so which copy runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterRef {
    Core(&'static str),
    Plugin(Box<PluginAdapter>),
}

pub const BUNDLED_ADAPTERS: &[BundledAdapter] = &[
    BundledAdapter {
        binary: "claude-agent-acp",
        package_json: include_bytes!("../../acp-worker/adapters/claude-agent-acp/package.json"),
        package_lock: include_bytes!(
            "../../acp-worker/adapters/claude-agent-acp/package-lock.json"
        ),
        sources: &[],
        entry: None,
        agent_cli: Some(AgentCli {
            binary: Cow::Borrowed("claude"),
            env: Cow::Borrowed("CLAUDE_CODE_EXECUTABLE"),
            display_name: Cow::Borrowed("Claude Code"),
        }),
    },
    BundledAdapter {
        binary: "codex-acp",
        package_json: include_bytes!("../../acp-worker/adapters/codex-acp/package.json"),
        package_lock: include_bytes!("../../acp-worker/adapters/codex-acp/package-lock.json"),
        sources: &[],
        entry: None,
        agent_cli: Some(AgentCli {
            binary: Cow::Borrowed("codex"),
            env: Cow::Borrowed("CODEX_PATH"),
            display_name: Cow::Borrowed("Codex CLI"),
        }),
    },
    BundledAdapter {
        binary: "pi-acp",
        package_json: include_bytes!("../../acp-worker/adapters/pi-acp/package.json"),
        package_lock: include_bytes!("../../acp-worker/adapters/pi-acp/package-lock.json"),
        sources: &[],
        entry: None,
        agent_cli: None,
    },
];

const DIGEST_FILE: &str = ".aoe-lock-digest";
/// Part of a plugin install's digest, so a change to how it installs reinstalls it.
const PLUGIN_RECIPE: &str = "npm ci --ignore-scripts v1";
/// Left out of an install with an agent CLI, as in core's, so the adapter's bundled CLI
/// packages are not downloaded.
const OMIT_OPTIONAL: &str = "--omit=optional";
/// Locked shared by each runner using a version dir, so an install removes
/// only versions nothing runs from.
const LEASE_FILE: &str = ".aoe-lease";

/// Staging and backup dirs older than this are assumed to be crash
/// leftovers and swept.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("aoe has no connector of its own named `{0}`")]
    UnknownAdapter(String),
    #[error("no usable npm found for the resolved Node at {0}")]
    NpmUnavailable(PathBuf),
    #[error("npm ci exited with {0}")]
    NpmFailed(String),
    #[error("npm ci did not finish within {}s", .0.as_secs())]
    NpmTimedOut(std::time::Duration),
    #[error("connector installation was cancelled")]
    Cancelled,
    #[error("connector `{0}` is missing after its install")]
    BinaryMissing(String),
    #[error("`{adapter}` needs Node {major}.{minor} or newer to run its sources; found {found}")]
    NodeTooOld {
        adapter: String,
        major: u32,
        minor: u32,
        found: String,
    },
    #[error("{0}")]
    Node(#[from] crate::acp::node::NodeError),
    #[error("{display_name} isn't installed: `{binary}` is not on PATH. Install it, then retry")]
    AgentCliMissing {
        display_name: String,
        binary: String,
    },
    #[error("adapter lock refused: {0}")]
    LockMismatch(String),
    /// The files are not the ones the plugin's grant approved, or can't be read.
    #[error("adapter lock refused: {0}")]
    NotApproved(String),
    #[error("`{0}` needs an install script, which aoe does not run for a plugin adapter")]
    NeedsInstallScript(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<AdapterLockError> for AdapterError {
    fn from(error: AdapterLockError) -> Self {
        match error {
            AdapterLockError::Mismatch(reason) => Self::LockMismatch(reason),
            AdapterLockError::Unreadable(reason) => {
                Self::NotApproved(format!("inputs unreadable: {reason}"))
            }
        }
    }
}

/// Each stream's last bytes kept in the log; lifecycle scripts can be verbose.
const NPM_LOG_TAIL_BYTES: usize = 16 * 1024;

fn log_npm_output(binary: &str, output: &std::process::Output) {
    let tail = |raw: &[u8]| {
        let text = String::from_utf8_lossy(raw);
        let mut cut = text.len().saturating_sub(NPM_LOG_TAIL_BYTES);
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        text[cut..].trim().to_string()
    };
    let (stdout, stderr) = (tail(&output.stdout), tail(&output.stderr));
    if output.status.success() {
        debug!(target: "acp.adapters", adapter = binary, %stdout, %stderr, "npm ci output");
    } else {
        warn!(target: "acp.adapters", adapter = binary, status = %output.status, %stdout, %stderr, "npm ci failed");
    }
}

pub fn lookup(binary: &str) -> Option<&'static BundledAdapter> {
    BUNDLED_ADAPTERS.iter().find(|a| a.binary == binary)
}

/// How a message names `binary`: by the Agent it connects, else by its own name.
pub fn connector_label(binary: &str) -> String {
    match lookup(binary).and_then(|adapter| adapter.agent_cli.as_ref()) {
        Some(cli) => format!("the {} connector", cli.display_name),
        None => format!("the {} connector", binary.trim_end_matches("-acp")),
    }
}

/// `package@version` for an adapter's single pinned npm dependency.
pub fn pinned_npm_spec(binary: &str) -> Option<String> {
    let manifest: serde_json::Value = serde_json::from_slice(lookup(binary)?.package_json).ok()?;
    let deps = manifest["dependencies"].as_object()?;
    let (name, version) = deps.iter().next().filter(|_| deps.len() == 1)?;
    Some(format!("{name}@{}", version.as_str()?))
}

pub fn is_bundled(binary: &str) -> bool {
    lookup(binary).is_some()
}

/// Prefix of the `--adapter` selector for aoe's own copy of a pinned adapter. No plugin id
/// starts with `@`, so it never names a plugin's agent.
pub const CORE_SELECTOR_PREFIX: &str = "@aoe:";

/// The pinned adapter a `@aoe:<binary>` selector names.
pub fn core_selector(selector: &str) -> Option<&'static BundledAdapter> {
    selector.strip_prefix(CORE_SELECTOR_PREFIX).and_then(lookup)
}

impl AdapterRef {
    pub fn binary(&self) -> &str {
        match self {
            Self::Core(binary) => binary,
            Self::Plugin(adapter) => &adapter.binary,
        }
    }

    pub fn agent_cli(&self) -> Option<AgentCli> {
        match self {
            Self::Core(binary) => lookup(binary).and_then(|a| a.agent_cli.clone()),
            Self::Plugin(adapter) => adapter.agent_cli.clone(),
        }
    }

    pub fn ships_sources(&self) -> bool {
        matches!(self, Self::Core(binary) if ships_sources(binary))
    }

    /// The version dir this build runs the adapter from, whether or not it exists yet.
    pub fn version_dir(&self, app_dir: &Path) -> Option<PathBuf> {
        match self {
            Self::Core(binary) => Some(adapter_dir(app_dir, binary)),
            Self::Plugin(adapter) => adapter.version_dir(app_dir),
        }
    }

    /// The binary of a complete, current install, else `None`.
    pub fn installed_bin(&self, app_dir: &Path) -> Option<PathBuf> {
        match self {
            Self::Core(binary) => installation_is_current(app_dir, binary)
                .then(|| installed_bin_path(app_dir, binary)),
            Self::Plugin(adapter) => adapter.installed_bin(app_dir),
        }
    }

    /// See [`runtime_is_ready`].
    pub fn runtime_is_ready(&self, app_dir: &Path) -> bool {
        match self {
            Self::Core(binary) => runtime_is_ready(app_dir, binary),
            Self::Plugin(adapter) => {
                adapter.installed_bin(app_dir).is_some()
                    && crate::acp::node::resolve_for("", app_dir, false).is_ok()
            }
        }
    }

    /// Why a plugin's adapter can't install: its grant covers no lock for it.
    pub fn unapproved(&self) -> Option<String> {
        match self {
            Self::Plugin(adapter) if adapter.granted_digest.is_none() => Some(format!(
                "plugin `{}` must be approved again before aoe installs `{}`: its \
                 package.json or package-lock.json is missing, unreadable or not covered by \
                 the plugin's approval; check the files in `{}`, then approve the plugin again",
                adapter.plugin_id, adapter.binary, adapter.package_dir
            )),
            _ => None,
        }
    }

    pub fn install_command(&self) -> String {
        match self {
            Self::Core(binary) => {
                format!("aoe acp doctor --fix --adapter {CORE_SELECTOR_PREFIX}{binary}")
            }
            Self::Plugin(adapter) => {
                format!(
                    "aoe acp doctor --fix --adapter {}:{}",
                    adapter.plugin_id, adapter.agent_id
                )
            }
        }
    }
}

impl AdapterRef {
    /// Names whose install this is, for the message that it is missing.
    pub fn copy_label(&self) -> String {
        match self {
            Self::Core(binary) => format!("aoe's copy of `{binary}`"),
            Self::Plugin(adapter) => {
                format!("plugin `{}`'s `{}`", adapter.plugin_id, adapter.binary)
            }
        }
    }
}

impl std::fmt::Display for AdapterRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Core(binary) => f.write_str(binary),
            Self::Plugin(adapter) => write!(f, "{} (plugin {})", adapter.binary, adapter.plugin_id),
        }
    }
}

fn one_component(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    )
}

/// `$AOE_DATA_DIR/acp-worker/plugin-adapters/<plugin_id>`, apart from core's installs so a
/// plugin's copy never stands in for core's. `None` for an id that is not one path component.
pub fn plugin_adapters_dir(app_dir: &Path, plugin_id: &str) -> Option<PathBuf> {
    one_component(plugin_id).then(|| {
        app_dir
            .join("acp-worker")
            .join("plugin-adapters")
            .join(plugin_id)
    })
}

fn plugin_install_digest(inputs_digest: &str, omit_optional: bool) -> String {
    let flags = if omit_optional { OMIT_OPTIONAL } else { "" };
    sha256_hex(format!("{inputs_digest}\0{PLUGIN_RECIPE}\0{flags}").as_bytes())
}

/// Runs the published connector `$0`, or the image's `$1`. The published link points to
/// `.aoe-entry` at the version root, so launch and cleanup use the same `.run.<pid>` directory.
/// Recheck the link after pinning the version, in case a reinstall switched it first.
pub const CONTAINER_LAUNCH_SCRIPT: &str = concat!(
    r#"b=$1; shift; if l=$(command -v "$0"); then b=$l; while t=$(readlink "$l"); do "#,
    r#"case $t in /*/lib/aoe-plugin-adapters/*/.aoe-entry) ;; *) break;; esac; "#,
    r#"r=${t%/*}/.run.$$; pin=; { : > "$r"; } 2>/dev/null && pin=1; "#,
    r#"if [ "$(readlink "$l")" = "$t" ]; then "#,
    r#"[ "$pin" ] || { echo "Can't keep the installed connector in use. Reinstall it and try again." >&2; exit 1; }; "#,
    r#"b=$(readlink "$t") || exit 1; break; fi; "#,
    r#"if [ "$pin" ]; then rm -f "$r"; fi; done; fi; exec "$b" "$@""#,
);

impl PluginAdapter {
    /// What a container's install of this adapter is called on PATH. The image's copy keeps the
    /// plain binary name, which a neutral boot runs. The approved lock is part of the name, so an
    /// install under an earlier approval never runs, even one that lands late.
    pub fn container_binary(&self) -> String {
        let lock = self.granted_digest.as_deref().unwrap_or_default();
        let key = [&self.plugin_id, &self.agent_id, &self.binary, lock].join("\0");
        format!("aoe-connector-{}", &sha256_hex(key.as_bytes())[..16])
    }

    /// Runs that install in a container, or the image's copy while there is none.
    pub(crate) fn container_argv(&self, args: &[String]) -> Vec<String> {
        [
            "sh",
            "-c",
            CONTAINER_LAUNCH_SCRIPT,
            &self.container_binary(),
            &self.binary,
        ]
        .map(str::to_string)
        .into_iter()
        .chain(args.iter().cloned())
        .collect()
    }

    /// `<plugin>/<agent>/<binary>`: holds each version of this adapter and its install lock.
    fn parent(&self, app_dir: &Path) -> Option<PathBuf> {
        (one_component(&self.agent_id) && one_component(&self.binary))
            .then(|| plugin_adapters_dir(app_dir, &self.plugin_id))
            .flatten()
            .map(|dir| dir.join(&self.agent_id).join(&self.binary))
    }

    fn version_dir(&self, app_dir: &Path) -> Option<PathBuf> {
        let digest =
            plugin_install_digest(self.granted_digest.as_deref()?, self.agent_cli.is_some());
        Some(self.parent(app_dir)?.join(&digest[..16]))
    }

    fn installed_bin(&self, app_dir: &Path) -> Option<PathBuf> {
        let dir = self.version_dir(app_dir)?;
        let expected =
            plugin_install_digest(self.granted_digest.as_deref()?, self.agent_cli.is_some());
        let marker = std::fs::read_to_string(dir.join(DIGEST_FILE)).ok()?;
        (marker.trim() == expected).then_some(())?;
        self.package_bin(&dir).ok()
    }

    /// The files in the plugin tree, when they are the ones `expected_digest` approved.
    fn approved_inputs(&self, expected_digest: &str) -> Result<AdapterInputs, AdapterError> {
        let inputs = adapter_lock::read_inputs(&self.plugin_dir, &self.package_dir)?;
        // Before the validation, so a changed file never reads as the author's mistake.
        if adapter_lock::inputs_digest(&inputs) != expected_digest {
            return Err(AdapterError::NotApproved(
                "the lock differs from the one approved".into(),
            ));
        }
        adapter_lock::validate(
            &inputs,
            &self.upstream_package,
            &self.upstream_pin,
            &self.binary,
        )?;
        Ok(inputs)
    }

    /// Locks the plugin's grant while it still approves this adapter's lock, for a caller that
    /// publishes an install under it.
    pub fn hold_approval(&self) -> Result<StorageFlock, AdapterError> {
        let grant = crate::session::get_app_dir()
            .and_then(|app_dir| lock_grant(&app_dir))
            .map_err(|e| std::io::Error::other(format!("{e:#}")))?;
        if self.granted_digest.is_none()
            || approved_digest(&self.plugin_id, &self.agent_id) != self.granted_digest
        {
            return Err(AdapterError::LockMismatch(
                "the plugin's approval changed during the install".into(),
            ));
        }
        Ok(grant)
    }

    /// What to tell a person when AoE refuses to install this adapter in a container.
    pub fn sandbox_refusal(&self, error: &AdapterError) -> String {
        let id = &self.plugin_id;
        match error {
            AdapterError::NotApproved(_) => files_not_approved(id),
            _ => format!(
                "AoE can't install the connector that plugin `{id}` pins. Ask the plugin's author for a fixed version."
            ),
        }
    }

    /// The approved files for an install in a Linux container, and the path of the pinned
    /// package's bin beneath the install. Optional packages stay in: nothing points a
    /// sandboxed adapter at a CLI outside its package.
    pub fn sandbox_inputs(
        &self,
        expected_digest: &str,
    ) -> Result<(AdapterInputs, String), AdapterError> {
        let inputs = self.approved_inputs(expected_digest)?;
        refuse_install_scripts(&inputs.package_lock, false, &CONTAINER_PLATFORM)?;
        let package = format!("node_modules/{}", self.upstream_package);
        let lock: serde_json::Value =
            serde_json::from_slice(&inputs.package_lock).unwrap_or_default();
        let bin = &lock["packages"][&package]["bin"];
        let bin = bin
            .as_str()
            .or_else(|| bin[&self.binary].as_str())
            .map(Path::new)
            .filter(|bin| {
                bin.components()
                    .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
            })
            .ok_or_else(|| AdapterError::BinaryMissing(self.binary.clone()))?;
        Ok((inputs, format!("{package}/{}", bin.display())))
    }

    /// The pinned package's own `bin` for `binary`, beneath the package: a dependency can
    /// put a same-named binary in `node_modules/.bin`.
    fn package_bin(&self, prefix: &Path) -> Result<PathBuf, AdapterError> {
        let package = prefix
            .join("node_modules")
            .join(&self.upstream_package)
            .canonicalize()?;
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(package.join("package.json"))?)
                .unwrap_or_default();
        if manifest["name"] != self.upstream_package.as_str()
            || manifest["version"] != self.upstream_pin.as_str()
        {
            return Err(AdapterError::LockMismatch(format!(
                "the installed package is not {}@{}",
                self.upstream_package, self.upstream_pin
            )));
        }
        let missing = || AdapterError::BinaryMissing(self.binary.clone());
        let rel = match &manifest["bin"] {
            serde_json::Value::Object(bins) => bins.get(&self.binary).and_then(|v| v.as_str()),
            serde_json::Value::String(path)
                if self.upstream_package.rsplit('/').next() == Some(self.binary.as_str()) =>
            {
                Some(path.as_str())
            }
            _ => None,
        }
        .ok_or_else(missing)?;
        let bin = package.join(rel).canonicalize().map_err(|_| missing())?;
        if bin.starts_with(&package) && bin.is_file() {
            Ok(bin)
        } else {
            Err(missing())
        }
    }
}

/// How a person fixes a plugin whose files changed since they approved it. A reserved id needs
/// its pinned release, so its edits can't be approved.
pub(crate) fn files_not_approved(plugin_id: &str) -> String {
    let reserved = aoe_plugin_api::PluginId::new(plugin_id.to_owned())
        .is_ok_and(|id| id.is_reserved_namespace());
    let approve = if reserved {
        ""
    } else {
        ", or approve them in the TUI's plugin manager"
    };
    format!(
        "Plugin `{plugin_id}`'s files are not the ones you approved. Run `aoe plugin update {plugin_id}` where the Daemon runs{approve}."
    )
}

/// `--ignore-scripts` would leave a package that needs its install script broken.
/// Optional entries are skipped when the install omits them or npm skips them on `platform`.
fn refuse_install_scripts(
    lock: &[u8],
    omit_optional: bool,
    platform: &NpmPlatform,
) -> Result<(), AdapterError> {
    let lock: serde_json::Value = serde_json::from_slice(lock).unwrap_or_default();
    match lock["packages"]
        .as_object()
        .into_iter()
        .flatten()
        .find(|(_, entry)| {
            entry["hasInstallScript"] == true
                && !(entry["optional"] == true && (omit_optional || platform.excludes(entry)))
        }) {
        Some((key, _)) => Err(AdapterError::NeedsInstallScript(key.clone())),
        None => Ok(()),
    }
}

/// Where npm runs, by npm's names. An unknown field rules out no package.
struct NpmPlatform {
    os: &'static str,
    cpu: Option<&'static str>,
    libc: Option<&'static str>,
}

/// A sandbox container, whose image can be for another CPU than the host's.
const CONTAINER_PLATFORM: NpmPlatform = NpmPlatform {
    os: "linux",
    cpu: None,
    libc: None,
};

impl NpmPlatform {
    fn host() -> Self {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => other,
        };
        let cpu = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            "x86" => "ia32",
            other => other,
        };
        let libc = if cfg!(target_env = "musl") {
            "musl"
        } else {
            "glibc"
        };
        Self {
            os,
            cpu: Some(cpu),
            libc: (os == "linux").then_some(libc),
        }
    }

    /// Whether the lock entry's `os`, `cpu` or `libc` fields rule this platform out.
    fn excludes(&self, entry: &serde_json::Value) -> bool {
        let excludes = |field: &str, host: &str| {
            let names: Vec<&str> = entry[field]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|name| name.as_str())
                .collect();
            let allowed = names.iter().filter(|name| !name.starts_with('!'));
            names
                .iter()
                .any(|name| name.strip_prefix('!') == Some(host))
                || (allowed.clone().count() > 0 && !allowed.into_iter().any(|name| *name == host))
        };
        excludes("os", self.os)
            || self.cpu.is_some_and(|cpu| excludes("cpu", cpu))
            || self.libc.is_some_and(|libc| excludes("libc", libc))
    }
}

/// `$AOE_DATA_DIR/acp-worker/adapter-versions`, the parent of every adapter's
/// version dirs. Not `adapters`: an aoe up to 1.28 sharing the data dir replaces
/// `adapters/<binary>` whole and knows no leases.
fn bundled_adapters_dir(app_dir: &Path) -> PathBuf {
    app_dir.join("acp-worker").join("adapter-versions")
}

/// Where aoe up to 1.28 installs each adapter, as a single unversioned `<binary>` dir.
fn legacy_adapters_dir(app_dir: &Path) -> PathBuf {
    app_dir.join("acp-worker").join("adapters")
}

/// The npm prefix of this build's version of the adapter. Each version gets
/// its own dir, so a reinstall never pulls files from under a running worker.
fn adapter_dir(app_dir: &Path, binary: &str) -> PathBuf {
    let version = lookup(binary).map(install_digest).unwrap_or_default();
    bundled_adapters_dir(app_dir)
        .join(binary)
        .join(&version[..version.len().min(16)])
}

/// The path Install writes `binary` to, whether or not it exists yet.
fn installed_bin_path(app_dir: &Path, binary: &str) -> PathBuf {
    let base = adapter_dir(app_dir, binary)
        .join("node_modules")
        .join(".bin")
        .join(binary);
    if cfg!(windows) {
        base.with_extension("cmd")
    } else {
        base
    }
}

/// Absolute path to a bundled adapter binary if it exists on disk, else
/// `None`.
pub fn bundled_adapter_bin(app_dir: &Path, binary: &str) -> Option<PathBuf> {
    let candidate = installed_bin_path(app_dir, binary);
    candidate.is_file().then_some(candidate)
}

/// Digest of everything the install is built from, so a source edit
/// reinstalls the same way a lock bump does.
fn install_digest(adapter: &BundledAdapter) -> String {
    let mut bytes: Vec<u8> = Vec::with_capacity(adapter.package_lock.len());
    bytes.extend_from_slice(adapter.package_lock);
    if adapter.agent_cli.is_some() {
        bytes.extend_from_slice(b"omit=optional\0");
    }
    for (path, contents) in adapter.sources {
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(contents);
        bytes.push(0);
    }
    sha256_hex(&bytes)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xF) as usize] as char);
    }
    out
}

/// Whether `binary` can start a turn here: installed and current, and its Node
/// runtime can run in-tree sources. The readiness rule `aoe setup` and the
/// wizard report is this one, so neither can call an adapter ready that launch
/// would refuse.
pub fn runtime_is_ready(app_dir: &Path, binary: &str) -> bool {
    if !installation_is_current(app_dir, binary) {
        return false;
    }
    // Every adapter's npm launcher needs a Node; in-tree sources need a newer one.
    let sources = ships_sources(binary);
    crate::acp::node::resolve_for("", app_dir, sources)
        .is_ok_and(|node| !sources || crate::acp::node::supports_strip_types(&node.version))
}

/// Whether `binary` is an in-tree adapter that runs from TypeScript sources.
pub fn ships_sources(binary: &str) -> bool {
    lookup(binary).is_some_and(|a| !a.sources.is_empty())
}

/// True when a complete, current install of `binary` is present: the digest
/// sidecar matches its embedded lockfile AND the binary exists.
pub fn installation_is_current(app_dir: &Path, binary: &str) -> bool {
    let Some(adapter) = lookup(binary) else {
        return false;
    };
    let expected = install_digest(adapter);
    let digest_ok = std::fs::read_to_string(adapter_dir(app_dir, binary).join(DIGEST_FILE))
        .map(|s| s.trim() == expected)
        .unwrap_or(false);
    digest_ok && bundled_adapter_bin(app_dir, binary).is_some()
}

/// Install (or upgrade) one pinned adapter into the data dir using `node`'s
/// npm. With `timeout`, npm's process group is killed once it passes.
pub fn install(
    app_dir: &Path,
    node: &ResolvedNode,
    binary: &str,
    timeout: Option<std::time::Duration>,
) -> Result<(), AdapterError> {
    install_with_cancel(app_dir, node, binary, timeout, &CancellationToken::new())
}

fn install_with_cancel(
    app_dir: &Path,
    node: &ResolvedNode,
    binary: &str,
    timeout: Option<std::time::Duration>,
    cancel: &CancellationToken,
) -> Result<(), AdapterError> {
    let adapter = lookup(binary).ok_or_else(|| AdapterError::UnknownAdapter(binary.to_string()))?;
    if installation_is_current(app_dir, binary) {
        info!(target: "acp.adapters", adapter = binary, "already current; nothing to install");
        return Ok(());
    }
    if !adapter.sources.is_empty() && !crate::acp::node::supports_strip_types(&node.version) {
        return Err(AdapterError::NodeTooOld {
            adapter: binary.to_string(),
            major: crate::acp::node::MIN_NODE_MAJOR,
            minor: crate::acp::node::MIN_NODE_MINOR,
            found: node.version.clone(),
        });
    }
    sweep_stale(&legacy_adapters_dir(app_dir));
    let mut files = vec![
        ("package.json", adapter.package_json),
        ("package-lock.json", adapter.package_lock),
    ];
    files.extend(adapter.sources.iter().copied());
    let build = VersionBuild {
        binary,
        parent: bundled_adapters_dir(app_dir).join(binary),
        digest: install_digest(adapter),
        files,
        npm_flags: if adapter.agent_cli.is_some() {
            &["--omit=optional"][..]
        } else {
            &[][..]
        },
    };
    let installed = build_version(
        &build,
        node,
        timeout,
        cancel,
        || installation_is_current(app_dir, binary),
        |staged| {
            if let Some(entry) = adapter.entry {
                write_entry_wrapper(staged, binary, entry)?;
            }
            let produced = staged.join("node_modules").join(".bin").join(binary);
            let produced = if cfg!(windows) {
                produced.with_extension("cmd")
            } else {
                produced
            };
            if produced.is_file() {
                Ok(None)
            } else {
                Err(AdapterError::BinaryMissing(binary.to_string()))
            }
        },
    )?;
    if installed {
        remove_legacy_install(app_dir, binary);
    }
    Ok(())
}

/// Install `adapter` from its plugin's `package_dir`. The inputs are read once, must
/// validate against the pin and hash to `expected_digest` (the inputs digest the plugin's
/// grant approved), and npm installs those same bytes, staged under the data dir. The
/// version publishes only while `approved_now`, read under the install and grant locks,
/// still returns `expected_digest`.
pub fn install_plugin(
    app_dir: &Path,
    node: &ResolvedNode,
    adapter: &PluginAdapter,
    expected_digest: &str,
    timeout: Option<std::time::Duration>,
    approved_now: impl Fn() -> Option<String>,
) -> Result<(), AdapterError> {
    install_plugin_with_cancel(
        app_dir,
        node,
        adapter,
        expected_digest,
        timeout,
        approved_now,
        &CancellationToken::new(),
    )
}

fn install_plugin_with_cancel(
    app_dir: &Path,
    node: &ResolvedNode,
    adapter: &PluginAdapter,
    expected_digest: &str,
    timeout: Option<std::time::Duration>,
    approved_now: impl Fn() -> Option<String>,
    cancel: &CancellationToken,
) -> Result<(), AdapterError> {
    sweep_orphaned_plugin_adapters(app_dir);
    let inputs = adapter.approved_inputs(expected_digest)?;
    let omit_optional = adapter.agent_cli.is_some();
    refuse_install_scripts(&inputs.package_lock, omit_optional, &NpmPlatform::host())?;
    let build = VersionBuild {
        binary: &adapter.binary,
        parent: adapter
            .parent(app_dir)
            .ok_or_else(|| AdapterError::UnknownAdapter(adapter.binary.clone()))?,
        digest: plugin_install_digest(expected_digest, omit_optional),
        files: vec![
            ("package.json", &inputs.package_json[..]),
            ("package-lock.json", &inputs.package_lock[..]),
        ],
        npm_flags: if omit_optional {
            &["--ignore-scripts", OMIT_OPTIONAL][..]
        } else {
            &["--ignore-scripts"][..]
        },
    };
    let final_dir = build.parent.join(&build.digest[..16]);
    build_version(
        &build,
        node,
        timeout,
        cancel,
        || adapter.package_bin(&final_dir).is_ok(),
        |staged| {
            adapter.package_bin(staged)?;
            let grant = lock_install_grant(app_dir, timeout.map(|_| cancel))?;
            // An update, rollback or uninstall since the caller read the grant.
            if approved_now().as_deref() != Some(expected_digest) {
                return Err(AdapterError::LockMismatch(
                    "the plugin's approval changed during the install".into(),
                ));
            }
            Ok(Some(grant))
        },
    )?;
    Ok(())
}

/// The adapter digest `plugin_id`'s grant in config approves for `agent_id` now, `None` while the
/// plugin is off. Read from disk, not the registry snapshot, since another process may have updated the plugin.
fn approved_digest(plugin_id: &str, agent_id: &str) -> Option<String> {
    let config = crate::session::Config::load().ok()?;
    let plugin = config
        .plugins
        .get(plugin_id)
        .filter(|plugin| plugin.enabled)?;
    let grant = plugin.grant.as_ref()?;
    grant.adapter_digests.get(agent_id).cloned()
}

/// One version of an adapter to build from `files`, staged side by side.
struct VersionBuild<'a> {
    binary: &'a str,
    /// Holds every version of the adapter and its install lock.
    parent: PathBuf,
    digest: String,
    files: Vec<(&'a str, &'a [u8])>,
    npm_flags: &'a [&'a str],
}

pub(crate) const GRANT_LOCK: &str = ".plugin-grant.lock";

fn remove_install_dir(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Held across a grant write that can still roll back, and across an adapter's approval
/// recheck and publish. Taken after `.install.lock`, never before it.
pub(crate) fn lock_grant(app_dir: &Path) -> anyhow::Result<StorageFlock> {
    crate::session::acquire_storage_flock(app_dir, GRANT_LOCK)
        .with_context(|| format!("locking {}", app_dir.join(GRANT_LOCK).display()))
}

/// [`lock_grant`] for a change that must not wait out a sandbox's switch to a new adapter. A
/// host publish holds the lock for one rename, so it gets two seconds.
pub(crate) fn try_lock_grant(app_dir: &Path) -> anyhow::Result<StorageFlock> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if let Some(grant) = crate::session::try_acquire_storage_flock(app_dir, GRANT_LOCK)
            .with_context(|| format!("locking {}", app_dir.join(GRANT_LOCK).display()))?
        {
            return Ok(grant);
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!(
                "Another plugin change or connector install is finishing, so this plugin was not changed. Try again in a minute."
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

const INSTALL_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(20);

// Observe the installer's first actual lock conflict, not a scheduling window.
// Each installer runs on its own thread, so other installs cannot signal it.
#[cfg(test)]
std::thread_local! {
    static INSTALL_WAIT: std::cell::Cell<Option<std::sync::mpsc::Sender<&'static str>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn signal_install_wait(lock: &'static str) {
    if let Some(waiter) = INSTALL_WAIT.take() {
        _ = waiter.send(lock);
    }
}

fn check_install_cancel(cancel: &CancellationToken) -> Result<(), AdapterError> {
    if cancel.is_cancelled() {
        return Err(AdapterError::Cancelled);
    }
    Ok(())
}

/// A sandbox switch can hold the grant while a host build finishes staging.
fn lock_install_grant(
    app_dir: &Path,
    cancel: Option<&CancellationToken>,
) -> Result<StorageFlock, AdapterError> {
    let Some(cancel) = cancel else {
        return lock_grant(app_dir).map_err(|e| std::io::Error::other(format!("{e:#}")).into());
    };
    loop {
        check_install_cancel(cancel)?;
        let grant = crate::session::try_acquire_storage_flock(app_dir, GRANT_LOCK)
            .with_context(|| format!("locking {}", app_dir.join(GRANT_LOCK).display()))
            .map_err(|e| std::io::Error::other(format!("{e:#}")))?;
        if let Some(grant) = grant {
            return Ok(grant);
        }
        #[cfg(test)]
        signal_install_wait("grant");
        std::thread::sleep(INSTALL_LOCK_POLL);
    }
}

fn lock_install_serial<'a>(
    installing: &'a std::sync::Mutex<()>,
    cancel: Option<&CancellationToken>,
) -> Result<std::sync::MutexGuard<'a, ()>, AdapterError> {
    use std::sync::TryLockError;

    let Some(cancel) = cancel else {
        return Ok(installing.lock().unwrap_or_else(|p| p.into_inner()));
    };
    loop {
        check_install_cancel(cancel)?;
        match installing.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
            Err(TryLockError::WouldBlock) => {
                #[cfg(test)]
                signal_install_wait("serial");
                std::thread::sleep(INSTALL_LOCK_POLL);
            }
        }
    }
}

/// Lock `parent/.install.lock`. An uninstall unlinks the file, so after locking, check the
/// held file is still the one at the path; otherwise reopen and retry.
fn lock_install(
    parent: &Path,
    cancel: Option<&CancellationToken>,
) -> Result<std::fs::File, AdapterError> {
    let path = parent.join(".install.lock");
    for _ in 0..8 {
        if let Some(cancel) = cancel {
            check_install_cancel(cancel)?;
        }
        std::fs::create_dir_all(parent)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        if let Some(cancel) = cancel {
            loop {
                check_install_cancel(cancel)?;
                match file.try_lock() {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock) => {
                        #[cfg(test)]
                        signal_install_wait("file");
                        std::thread::sleep(INSTALL_LOCK_POLL);
                    }
                    Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
                }
            }
        } else {
            file.lock()?;
        }
        if lock_is_current(&file, &path) {
            return Ok(file);
        }
    }
    Err(std::io::Error::other("the install lock keeps being removed").into())
}

#[cfg(unix)]
fn lock_is_current(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(held), Ok(at_path)) => held.dev() == at_path.dev() && held.ino() == at_path.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn lock_is_current(_file: &std::fs::File, path: &Path) -> bool {
    path.exists()
}

/// Run `npm ci` for `build` in a staging dir, check it with `verify`, then publish it as
/// its version dir. `Ok(false)` when another install already published a version that
/// carries its digest and passes `installed`.
fn build_version(
    build: &VersionBuild<'_>,
    node: &ResolvedNode,
    timeout: Option<std::time::Duration>,
    cancel: &CancellationToken,
    installed: impl Fn() -> bool,
    verify: impl FnOnce(&Path) -> Result<Option<StorageFlock>, AdapterError>,
) -> Result<bool, AdapterError> {
    static INSTALLING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    build_version_with_mutex(&INSTALLING, build, node, timeout, cancel, installed, verify)
}

fn build_version_with_mutex(
    installing: &std::sync::Mutex<()>,
    build: &VersionBuild<'_>,
    node: &ResolvedNode,
    timeout: Option<std::time::Duration>,
    cancel: &CancellationToken,
    installed: impl Fn() -> bool,
    verify: impl FnOnce(&Path) -> Result<Option<StorageFlock>, AdapterError>,
) -> Result<bool, AdapterError> {
    let bounded_cancel = timeout.map(|_| cancel);
    let _serialized = lock_install_serial(installing, bounded_cancel)?;
    check_install_cancel(cancel)?;
    let (binary, parent) = (build.binary, &build.parent);
    let final_dir = parent.join(&build.digest[..build.digest.len().min(16)]);
    // `aoe acp doctor --fix` and the Daemon can install at once.
    let _install_lock = lock_install(parent, bounded_cancel)?;
    check_install_cancel(cancel)?;
    let current = std::fs::read_to_string(final_dir.join(DIGEST_FILE))
        .is_ok_and(|marker| marker.trim() == build.digest);
    if current && installed() {
        return Ok(false);
    }
    sweep_stale(parent);

    // Build in a sibling temp dir, then publish by rename so readers never
    // see a half-built node_modules.
    let tmp = parent.join(format!(".tmp.{}", std::process::id()));
    remove_install_dir(&tmp)?;
    std::fs::create_dir_all(&tmp)?;
    for (path, contents) in &build.files {
        let target = tmp.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, contents)?;
    }

    let (program, args) = npm_ci_argv(node, build.npm_flags)
        .ok_or_else(|| AdapterError::NpmUnavailable(node.path.clone()))?;
    info!(
        target: "acp.adapters",
        adapter = binary,
        program = %program.display(),
        "installing ACP adapter via npm ci"
    );
    let mut cmd = std::process::Command::new(&program);
    cmd.args(&args).current_dir(&tmp);
    // The npm CLI itself is `#!/usr/bin/env node`; make sure the resolved
    // node is reachable when it is not already on PATH.
    prepend_dir_to_path(&mut cmd, node.path.parent());
    let status = match timeout {
        // The Daemon's install: npm's output goes to the aoe log, not the Daemon's stdio.
        Some(limit) => crate::process::run_until_cancelled_process_group_keeping_tail(
            &mut cmd, limit, cancel, None,
        )
        .map(|output| {
            let output = output.ok_or_else(|| {
                if cancel.is_cancelled() {
                    AdapterError::Cancelled
                } else {
                    AdapterError::NpmTimedOut(limit)
                }
            })?;
            log_npm_output(binary, &output);
            Ok(output.status)
        }),
        None => cmd.status().map(Ok),
    }
    .map_err(AdapterError::from)
    .and_then(std::convert::identity)
    .inspect_err(|_| {
        _ = std::fs::remove_dir_all(&tmp);
    })?;
    if !status.success() {
        _ = std::fs::remove_dir_all(&tmp);
        return Err(AdapterError::NpmFailed(status.to_string()));
    }
    // A grant lock from `verify` is held until the version is published and the old ones pruned.
    let _grant = verify(&tmp).inspect_err(|_| {
        _ = std::fs::remove_dir_all(&tmp);
    })?;

    // Published with its lease, so cleanup never finds a live version without one.
    std::fs::write(tmp.join(LEASE_FILE), b"")?;
    // Completion marker, written last: an interrupted install never leaves
    // a matching digest behind.
    std::fs::write(tmp.join(DIGEST_FILE), format!("{}\n", build.digest))?;

    check_install_cancel(cancel).inspect_err(|_| {
        _ = std::fs::remove_dir_all(&tmp);
    })?;
    // Anything here failed the digest check, so it is an incomplete install.
    remove_install_dir(&final_dir)
        .and_then(|()| std::fs::rename(&tmp, &final_dir))
        .inspect_err(|_| {
            _ = std::fs::remove_dir_all(&tmp);
        })?;
    info!(target: "acp.adapters", adapter = binary, "installed");
    remove_unused_versions(parent, &final_dir);
    Ok(true)
}

/// Make `adapter`'s copy ready to launch, downloading Node first when none can
/// run it. The one install path: spawn, `doctor --fix` and `aoe setup` all call
/// it. Network steps are bounded by `timeout`.
pub async fn ensure(
    app_dir: &Path,
    adapter: &AdapterRef,
    timeout: Option<std::time::Duration>,
) -> Result<(), AdapterError> {
    static ENSURING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _serialized = ENSURING.lock().await;
    if adapter.runtime_is_ready(app_dir) {
        return Ok(());
    }
    if let Some(reason) = adapter.unapproved() {
        return Err(AdapterError::LockMismatch(reason));
    }
    let sources = adapter.ships_sources();
    let dir = app_dir.to_path_buf();
    let resolved =
        tokio::task::spawn_blocking(move || crate::acp::node::resolve_for("", &dir, sources))
            .await
            .map_err(std::io::Error::other)?;
    // Startup resolves the override first too, so a download would not reach it.
    let overridden = std::env::var_os("AOE_ACP_NODE").is_some_and(|v| !v.is_empty());
    let usable =
        |node: &ResolvedNode| !sources || crate::acp::node::supports_strip_types(&node.version);
    let node = match resolved {
        Ok(node) if usable(&node) => node,
        Ok(node) if overridden => {
            return Err(AdapterError::NodeTooOld {
                adapter: adapter.to_string(),
                major: crate::acp::node::MIN_NODE_MAJOR,
                minor: crate::acp::node::MIN_NODE_MINOR,
                found: node.version,
            });
        }
        Ok(_) => crate::acp::node::download(app_dir, timeout).await?,
        Err(
            crate::acp::node::NodeError::NoNode(_) | crate::acp::node::NodeError::TooOld { .. },
        ) if !overridden => crate::acp::node::download(app_dir, timeout).await?,
        Err(e) => return Err(e.into()),
    };
    let (dir, adapter) = (app_dir.to_path_buf(), adapter.clone());
    // Each bounded install owns its cancellation signal. Dropping a queued waiter
    // cannot affect another install, and dropping the owner also stops its npm.
    let cancel = CancellationToken::new();
    let _cancel_on_drop = timeout.map(|_| cancel.clone().drop_guard());
    tokio::task::spawn_blocking(move || match &adapter {
        AdapterRef::Core(binary) => install_with_cancel(&dir, &node, binary, timeout, &cancel),
        // Checked above; an empty digest matches no inputs.
        AdapterRef::Plugin(plugin) => {
            let granted = plugin.granted_digest.as_deref().unwrap_or_default();
            install_plugin_with_cancel(
                &dir,
                &node,
                plugin,
                granted,
                timeout,
                || approved_digest(&plugin.plugin_id, &plugin.agent_id),
                &cancel,
            )
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

/// `AOE_ACP_ADAPTERS_DIR` holds prebuilt pinned adapters, one executable per
/// binary name. When set, aoe runs those and never installs its own.
pub fn prebuilt_dir() -> Option<PathBuf> {
    std::env::var_os("AOE_ACP_ADAPTERS_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// Why a Session start can't run `adapter`, or `None` when it can: from the
/// prebuilt dir (core's only), or aoe's own install, which a start makes while
/// `auto_install` is on, once the agent CLI it drives is found.
pub fn pinned_launch_block(
    adapter: &AdapterRef,
    environment: &[(String, String)],
    cwd: Option<&Path>,
    auto_install: bool,
) -> Option<String> {
    if let (AdapterRef::Core(binary), Some(dir)) = (adapter, prebuilt_dir()) {
        return (!dir.join(binary).is_file()).then(|| {
            format!(
                "`{binary}` isn't in AOE_ACP_ADAPTERS_DIR ({})",
                dir.display()
            )
        });
    }
    if let Some(reason) = adapter.unapproved() {
        return Some(reason);
    }
    if let Some(Err(error)) = adapter
        .agent_cli()
        .map(|cli| agent_cli_env(&cli, environment, cwd.unwrap_or(Path::new("/"))))
    {
        if cwd.is_some() || !has_relative_path_entry(environment) {
            return Some(error.to_string());
        }
    }
    let installed =
        || crate::session::get_app_dir().is_ok_and(|dir| adapter.runtime_is_ready(&dir));
    (!auto_install && !installed()).then(|| {
        format!(
            "{} isn't installed, and acp.auto_install_adapters is off. Install it with: {}",
            adapter.copy_label(),
            adapter.install_command()
        )
    })
}

/// Whether the Session's PATH has an entry only a project directory can resolve.
fn has_relative_path_entry(environment: &[(String, String)]) -> bool {
    environment
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .is_some_and(|(_, path)| std::env::split_paths(path).any(|entry| entry.is_relative()))
}

/// The `(variable, path)` that points an adapter at the user's agent `cli`.
/// Looks on the PATH set in `environment`, with relative entries resolved
/// against the Session's `cwd`, then the Daemon's PATH and node-manager dirs.
pub fn agent_cli_env(
    cli: &AgentCli,
    environment: &[(String, String)],
    cwd: &Path,
) -> Result<(String, PathBuf), AdapterError> {
    let env = cli.env.to_string();
    // A path the user set for the CLI wins over any lookup.
    if let Some((_, path)) = environment.iter().rev().find(|(key, _)| *key == env) {
        return Ok((env, PathBuf::from(path)));
    }
    // The Session's PATH comes first, as it would for the adapter's own lookup.
    let configured = environment
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .and_then(|(_, path)| which::which_in(cli.binary.as_ref(), Some(path), cwd).ok());
    configured
        .or_else(|| crate::acp::acp_client::find_agent_binary(&cli.binary))
        .map(|path| (env, path))
        .ok_or_else(|| AdapterError::AgentCliMissing {
            display_name: cli.display_name.to_string(),
            binary: cli.binary.to_string(),
        })
}

/// The launcher for an in-tree agent: `node --experimental-strip-types`
/// on the entry script, with `node` taken from `PATH`, which the spawn
/// prepends the resolved Node's directory to (`bundled_resolution`).
fn write_entry_wrapper(install_dir: &Path, binary: &str, entry: &str) -> std::io::Result<()> {
    let bin = install_dir.join("node_modules").join(".bin");
    std::fs::create_dir_all(&bin)?;
    if cfg!(windows) {
        let script = format!(
            "@echo off\r\nnode --experimental-strip-types \"%~dp0..\\..\\{}\" %*\r\n",
            entry.replace('/', "\\")
        );
        std::fs::write(bin.join(binary).with_extension("cmd"), script)?;
        return Ok(());
    }
    let path = bin.join(binary);
    let script = format!(
        "#!/bin/sh\nexec node --experimental-strip-types \"$(dirname \"$0\")/../../{entry}\" \"$@\"\n"
    );
    std::fs::write(&path, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Build the argv for `npm ci` plus `extra` flags, run from the target dir.
fn npm_ci_argv(node: &ResolvedNode, extra: &[&str]) -> Option<(PathBuf, Vec<String>)> {
    let ci_flags = || -> Vec<String> {
        ["ci", "--no-audit", "--no-fund"]
            .iter()
            .chain(extra)
            .map(|flag| flag.to_string())
            .collect()
    };
    if matches!(node.source, NodeSource::Bundled) {
        // `<root>/bin/node` -> `<root>`.
        if let Some(root) = node.path.parent().and_then(|p| p.parent()) {
            let npm_cli = root
                .join("lib")
                .join("node_modules")
                .join("npm")
                .join("bin")
                .join("npm-cli.js");
            if npm_cli.is_file() {
                let mut args = vec![npm_cli.to_string_lossy().into_owned()];
                args.extend(ci_flags());
                return Some((node.path.clone(), args));
            }
        }
    }
    let npm = which::which("npm").ok()?;
    Some((npm, ci_flags()))
}

/// The version dir an explicit adapter path in `argv` runs from: `<root>/<binary>/<version>` under
/// core's installs, `<root>/<plugin_id>/<agent_id>/<binary>/<version>` under a plugin's.
pub fn explicit_version_dir<'a>(
    app_dir: &Path,
    argv: impl IntoIterator<Item = &'a str>,
) -> Option<PathBuf> {
    let core = bundled_adapters_dir(app_dir);
    let plugin = app_dir.join("acp-worker").join("plugin-adapters");
    argv.into_iter().find_map(|arg| {
        [(&core, 2), (&plugin, 4)]
            .into_iter()
            .find_map(|(root, depth)| {
                let rest = Path::new(arg).strip_prefix(root).ok()?;
                let parts: Vec<_> = rest.components().take(depth).collect();
                (parts.len() == depth
                    && parts
                        .iter()
                        .all(|part| matches!(part, Component::Normal(_))))
                .then(|| parts.iter().fold(root.clone(), |dir, part| dir.join(part)))
            })
    })
}

/// Hold a shared lease on `version_dir`, the version an adapter resolved to, for
/// as long as the returned file lives. An error once cleanup has removed the
/// version, which then must not start.
pub fn hold_version_lease(version_dir: &Path) -> std::io::Result<std::fs::File> {
    hold_version_lease_after(version_dir, || {})
}

/// `after_open` runs between opening the lease file and locking it.
fn hold_version_lease_after(
    version_dir: &Path,
    mut after_open: impl FnMut(),
) -> std::io::Result<std::fs::File> {
    let path = version_dir.join(LEASE_FILE);
    for _ in 0..8 {
        // Never created here: a lease made inside a dir being removed would protect nothing.
        let lease = std::fs::OpenOptions::new().write(true).open(&path)?;
        after_open();
        lease.lock_shared()?;
        // Cleanup may have removed the version, even reinstalled it, while this waited:
        // a lock on an unlinked file protects nothing.
        if lock_is_current(&lease, &path) && version_dir.join(DIGEST_FILE).is_file() {
            return Ok(lease);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("{} was removed", version_dir.display()),
    ))
}

/// Remove the versions in `parent` other than `current` that no runner holds.
fn remove_unused_versions(parent: &Path, current: &Path) {
    remove_retired(retire_unused_versions(parent, current));
}

fn remove_retired(versions: Vec<PathBuf>) {
    for path in versions {
        if let Err(error) = std::fs::remove_dir_all(&path) {
            warn!(target: "acp.adapters", path = %path.display(), %error, "failed to remove an old adapter version");
        }
    }
}

/// Moves those versions aside, which is quick, for the caller to remove.
fn retire_unused_versions(parent: &Path, current: &Path) -> Vec<PathBuf> {
    let mut retired = Vec::new();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return retired;
    };
    // Listed first: the renames below add entries to the same dir.
    for entry in entries.flatten().collect::<Vec<_>>() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path == current || name.starts_with(".tmp.") || name == ".install.lock" {
            continue;
        }
        // Created if missing, so a runner that opens it next waits on this lock.
        let Ok(lease) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.join(LEASE_FILE))
        else {
            continue;
        };
        // Held through the move, so no runner can lease the version midway.
        if lease.try_lock().is_err() {
            continue;
        }
        let aside = parent.join(format!(".old.{}", uuid::Uuid::new_v4().simple()));
        match std::fs::rename(&path, &aside) {
            Ok(()) => retired.push(aside),
            Err(error) => {
                warn!(target: "acp.adapters", path = %path.display(), %error, "failed to retire an old adapter version")
            }
        }
    }
    retired
}

/// Remove an uninstalled plugin's adapters. A version a runner leases and a binary dir an install
/// is using stay for a later sweep.
pub fn remove_uninstalled_plugin_adapters(app_dir: &Path, plugin_id: &str) {
    remove_orphaned_plugin_adapters(app_dir, plugin_id, |agent_id, binary| {
        (!adapter_is_declared(app_dir, plugin_id, agent_id, binary)).then_some(())
    });
}

/// Removes each `(agent, binary)` that `orphaned` returns a guard for. The guard lives until the
/// versions are out of reach, not through the slow removal.
fn remove_orphaned_plugin_adapters<G>(
    app_dir: &Path,
    plugin_id: &str,
    orphaned: impl Fn(&std::ffi::OsStr, &std::ffi::OsStr) -> Option<G>,
) {
    let Some(root) = plugin_adapters_dir(app_dir, plugin_id) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    for agent in entries.flatten() {
        let agent_dir = agent.path();
        let Ok(binaries) = std::fs::read_dir(&agent_dir) else {
            continue;
        };
        for entry in binaries.flatten() {
            let parent = entry.path();
            // An install may replace the lock file between open and lock: reopen then.
            for _ in 0..8 {
                let Ok(install_lock) = std::fs::OpenOptions::new()
                    .write(true)
                    .open(parent.join(".install.lock"))
                else {
                    break;
                };
                if install_lock.try_lock().is_err() {
                    break;
                }
                let Some(guard) = orphaned(&agent.file_name(), &entry.file_name()) else {
                    break;
                };
                if clean_locked_binary_dir(&parent, &install_lock, guard) {
                    break;
                }
            }
        }
        _ = std::fs::remove_dir(&agent_dir);
    }
    _ = std::fs::remove_dir(&root);
}

/// Whether the installed `plugin_id` declares `binary` as `agent_id`'s adapter. Read from disk:
/// the registry leaves out disabled plugins, and another process may have updated this one.
/// Every adapter counts as declared while an update, also an interrupted one, can still roll back
/// to the old manifest, without a readable manifest while config lists the plugin, and without a
/// readable config.
fn adapter_is_declared(
    app_dir: &Path,
    plugin_id: &str,
    agent_id: &std::ffi::OsStr,
    binary: &std::ffi::OsStr,
) -> bool {
    // Without a readable config, a backup can't be told from a plugin.
    let Ok(config) = crate::session::Config::load() else {
        return true;
    };
    let is_listed = |id: &str| config.plugins.contains_key(id);
    let plugins = crate::plugin::plugins_dir_in(app_dir);
    // `<id>.bak` can also be an installed plugin of its own.
    let backup = format!("{plugin_id}.bak");
    if plugins.join(&backup).exists() && !is_listed(&backup) {
        return true;
    }
    let manifest = std::fs::read_to_string(plugins.join(plugin_id).join("aoe-plugin.toml"))
        .ok()
        .and_then(|text| aoe_plugin_api::PluginManifest::from_toml_str(&text).ok());
    let Some(manifest) = manifest else {
        return is_listed(plugin_id);
    };
    manifest
        .agent_integrations
        .iter()
        .filter_map(|integration| integration.acp.as_ref())
        .filter(|acp| agent_id == acp.id.as_str())
        .filter_map(|acp| acp.adapter.as_ref())
        .any(|adapter| {
            binary == crate::acp::resolved_agent::adapter_binary(&adapter.upstream_package)
        })
}

/// Remove the unleased versions in `parent`, and `parent` when none is left, while holding
/// its install lock. `false` without removing when `lock` is no longer the file at the path.
/// `guard` is dropped once the versions are moved aside.
fn clean_locked_binary_dir<G>(parent: &Path, lock: &std::fs::File, guard: G) -> bool {
    if !lock_is_current(lock, &parent.join(".install.lock")) {
        return false;
    }
    let retired = retire_unused_versions(parent, Path::new(""));
    drop(guard);
    remove_retired(retired);
    sweep_stale(parent);
    // Only the lock left: the binary has no version, so the dir goes with it.
    let empty = std::fs::read_dir(parent)
        .is_ok_and(|rest| rest.flatten().all(|e| e.file_name() == ".install.lock"));
    if empty {
        _ = std::fs::remove_dir_all(parent);
    }
    true
}

/// Remove the adapter installs no plugin declares any more, which an update or an uninstall left.
/// Each decision holds the plugin operation lock until the versions are moved aside, so an update
/// can't take the manifest back in between; while one runs or waits for recovery, everything stays
/// for a later sweep.
pub fn sweep_orphaned_plugin_adapters(app_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(app_dir.join("acp-worker").join("plugin-adapters")) else {
        return;
    };
    for entry in entries.flatten() {
        if let Some(id) = entry.file_name().to_str() {
            remove_orphaned_plugin_adapters(app_dir, id, |agent_id, binary| {
                let operation = crate::session::try_acquire_storage_flock(
                    app_dir,
                    crate::plugin::install::OPERATION_LOCK,
                )
                .ok()
                .flatten()?;
                crate::plugin::install::check_recovery_evidence_inner(false).ok()?;
                (!adapter_is_declared(app_dir, id, agent_id, binary)).then_some(operation)
            });
        }
    }
}

/// Remove the unversioned copy of `binary`, once no worker runs that adapter.
fn remove_legacy_install(app_dir: &Path, binary: &str) {
    let dir = legacy_adapters_dir(app_dir).join(binary);
    let in_use = || {
        crate::process::worker_registry::list()
            .map(|workers| workers.iter().any(|w| w.agent_name == binary))
            .unwrap_or(true)
    };
    if !dir.exists() || in_use() {
        return;
    }
    if let Err(error) = std::fs::remove_dir_all(&dir) {
        warn!(target: "acp.adapters", path = %dir.display(), %error, "failed to remove the unversioned adapter install");
    }
}

/// Remove crash leftovers.
fn sweep_stale(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.contains(".tmp.") && !name.contains(".old.") {
            continue;
        }
        let old_enough = entry
            .metadata()
            .and_then(|m| m.modified())
            .and_then(|t| t.elapsed().map_err(std::io::Error::other))
            .map(|age| age > STALE_AFTER)
            .unwrap_or(false);
        if !old_enough {
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(entry.path()) {
            warn!(target: "acp.adapters", path = %entry.path().display(), error = %e, "failed to sweep stale adapter dir");
        }
    }
}

/// Prepend `dir` (if any) to the child's PATH.
fn prepend_dir_to_path(cmd: &mut std::process::Command, dir: Option<&Path>) {
    let Some(dir) = dir else {
        return;
    };
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![dir.to_path_buf()];
    dirs.extend(std::env::split_paths(&current));
    if let Ok(joined) = std::env::join_paths(&dirs) {
        cmd.env("PATH", joined);
    }
}

/// Fixtures for an install under a test app dir.
#[cfg(test)]
pub(crate) mod test_fixtures {
    use super::*;

    pub(crate) fn touch_bin(app_dir: &Path, binary: &str) {
        let bin = installed_bin_path(app_dir, binary);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(bin, b"#!/usr/bin/env node\n").unwrap();
    }

    /// The version dir `binary` installs into, and its lease file.
    pub(crate) fn installed_dir(app_dir: &Path, binary: &str) -> (PathBuf, PathBuf) {
        let dir = adapter_dir(app_dir, binary);
        let lease = dir.join(LEASE_FILE);
        (dir, lease)
    }

    /// Marks the install current and publishes its lease, as a finished `install` does.
    pub(crate) fn write_digest(app_dir: &Path, binary: &str) {
        let adapter = lookup(binary).unwrap();
        std::fs::write(adapter_dir(app_dir, binary).join(LEASE_FILE), b"").unwrap();
        std::fs::write(
            adapter_dir(app_dir, binary).join(DIGEST_FILE),
            format!("{}\n", install_digest(adapter)),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::{touch_bin, write_digest};
    use super::*;

    #[test]
    fn explicit_version_dir_names_the_version_of_a_managed_path() {
        let app = Path::new("/app");
        let dir = |argv: &[&str]| explicit_version_dir(app, argv.iter().copied());
        let core = "/app/acp-worker/adapter-versions/bin/v1";
        let plugin = "/app/acp-worker/plugin-adapters/p/a/bin/v1";
        assert_eq!(
            dir(&[&format!("{core}/node_modules/.bin/bin")]),
            Some(core.into())
        );
        assert_eq!(
            dir(&["node", &format!("{plugin}/cli.js")]),
            Some(plugin.into())
        );
        assert_eq!(dir(&["/app/acp-worker/adapter-versions/bin"]), None);
        assert_eq!(dir(&["/app/acp-worker/plugin-adapters/p/a/bin"]), None);
        assert_eq!(dir(&["/usr/bin/node"]), None);
    }

    #[test]
    fn installation_is_current_requires_matching_digest_and_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path();
        assert!(!installation_is_current(app, "claude-agent-acp"));

        touch_bin(app, "claude-agent-acp");
        // Binary present but no digest sidecar: incomplete, not current.
        assert!(!installation_is_current(app, "claude-agent-acp"));

        write_digest(app, "claude-agent-acp");
        assert!(installation_is_current(app, "claude-agent-acp"));
        // Installing one adapter must not make a sibling look installed.
        assert!(bundled_adapter_bin(app, "codex-acp").is_none());

        // A stale digest (an aoe upgrade bumped the pin) forces reinstall.
        std::fs::write(
            adapter_dir(app, "claude-agent-acp").join(DIGEST_FILE),
            "deadbeef\n",
        )
        .unwrap();
        assert!(!installation_is_current(app, "claude-agent-acp"));
        // An unknown adapter is never "current".
        assert!(!installation_is_current(app, "not-an-adapter"));
    }

    /// A plugin's adapter named like core's lives in its own dir, and neither install
    /// stands in for the other.
    #[test]
    fn a_plugin_adapter_never_shares_cores_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path();
        let (binary, package) = ("claude-agent-acp", "@agentclientprotocol/claude-agent-acp");
        let granted = "ab".repeat(32);
        let adapter = PluginAdapter {
            plugin_id: "acme".into(),
            plugin_dir: app.join("plugin"),
            agent_id: "acme-agent".into(),
            binary: binary.into(),
            args: Vec::new(),
            upstream_package: package.into(),
            upstream_pin: "1.0.0".into(),
            package_dir: "adapter".into(),
            agent_cli: None,
            granted_digest: Some(granted.clone()),
        };
        let sibling = PluginAdapter {
            agent_id: "acme-other".into(),
            ..adapter.clone()
        };
        let reapproved = PluginAdapter {
            granted_digest: Some("cd".repeat(32)),
            ..adapter.clone()
        };
        assert_ne!(reapproved.container_binary(), adapter.container_binary());
        let (core, plugin) = (
            AdapterRef::Core(binary),
            AdapterRef::Plugin(Box::new(adapter)),
        );
        let version = plugin.version_dir(app).unwrap();
        assert_ne!(sibling.version_dir(app), Some(version.clone()));
        assert!(version.starts_with(plugin_adapters_dir(app, "acme").unwrap()));
        assert!(plugin_adapters_dir(app, "..").is_none());

        let installed = version.join("node_modules").join(package);
        std::fs::create_dir_all(installed.join("dist")).unwrap();
        std::fs::write(installed.join("dist/index.js"), "").unwrap();
        let manifest = serde_json::json!({"name": package, "version": "1.0.0", "bin": {binary: "dist/index.js"}});
        std::fs::write(installed.join("package.json"), manifest.to_string()).unwrap();
        std::fs::write(
            version.join(DIGEST_FILE),
            plugin_install_digest(&granted, false),
        )
        .unwrap();
        assert!(plugin.installed_bin(app).is_some());
        assert!(
            core.installed_bin(app).is_none(),
            "the plugin's copy ran as core's"
        );

        std::fs::remove_dir_all(&version).unwrap();
        touch_bin(app, binary);
        write_digest(app, binary);
        assert!(core.installed_bin(app).is_some());
        assert!(
            plugin.installed_bin(app).is_none(),
            "core's copy ran as the plugin's"
        );
    }

    /// Inputs that fail the lock check, differ from the approved digest, or need an
    /// install script never reach npm, and leave nothing installed.
    #[test]
    fn a_plugin_install_refuses_inputs_it_cannot_trust() {
        let tmp = tempfile::tempdir().unwrap();
        let (app, plugin_dir) = (tmp.path().join("app"), tmp.path().join("plugin"));
        std::fs::create_dir_all(plugin_dir.join("adapter")).unwrap();
        let adapter = PluginAdapter {
            plugin_id: "acme".into(),
            plugin_dir: plugin_dir.clone(),
            agent_id: "acme-agent".into(),
            binary: "up".into(),
            args: Vec::new(),
            upstream_package: "up".into(),
            upstream_pin: "1.0.0".into(),
            package_dir: "adapter".into(),
            agent_cli: None,
            granted_digest: None,
        };
        let node = ResolvedNode {
            path: PathBuf::from("/nonexistent/node"),
            version: "v99.0.0".to_string(),
            source: NodeSource::Bundled,
        };
        let lock = |resolved: &str, scripted: bool| {
            serde_json::json!({"lockfileVersion": 3, "packages": {
                "": {"dependencies": {"up": "1.0.0"}},
                "node_modules/up": {"version": "1.0.0", "resolved": resolved, "integrity": "sha512-a",
                    "bin": {"up": "x.js"}, "hasInstallScript": scripted}}})
        };
        let good = "https://registry.npmjs.org/up/-/up-1.0.0.tgz";
        let cases = [
            (
                "foreign tarball",
                lock("https://evil.test/up-1.0.0.tgz", false),
                false,
            ),
            ("unapproved lock", lock(good, false), true),
            (
                "unapproved lock that is not valid either",
                lock("https://evil.test/up-1.0.0.tgz", false),
                true,
            ),
            ("install script", lock(good, true), false),
        ];
        for (label, lock, unapproved) in cases {
            let dir = plugin_dir.join("adapter");
            std::fs::write(
                dir.join("package.json"),
                r#"{"dependencies": {"up": "1.0.0"}}"#,
            )
            .unwrap();
            std::fs::write(dir.join("package-lock.json"), lock.to_string()).unwrap();
            let inputs = adapter_lock::read_inputs(&plugin_dir, "adapter").unwrap();
            let digest = match unapproved {
                true => "0".repeat(64),
                false => adapter_lock::inputs_digest(&inputs),
            };
            let result = install_plugin(&app, &node, &adapter, &digest, None, || {
                Some(digest.clone())
            });
            let refused = match label {
                "install script" => matches!(result, Err(AdapterError::NeedsInstallScript(_))),
                "foreign tarball" => matches!(result, Err(AdapterError::LockMismatch(_))),
                _ => matches!(result, Err(AdapterError::NotApproved(_))),
            };
            assert!(refused, "{label}: {result:?}");
            let error = adapter.sandbox_inputs(&digest).err().expect(label);
            // Only a changed file is the user's to approve; the rest is the author's to fix.
            let text = adapter.sandbox_refusal(&error);
            assert_eq!(
                text.contains("aoe plugin update acme"),
                unapproved,
                "{text}"
            );
            assert_eq!(text.contains("plugin's author"), !unapproved, "{text}");
        }
        assert!(!app.exists());
    }

    #[test]
    fn install_scripts_are_refused_unless_the_install_omits_the_entry() {
        let lock = |optional: bool, os: serde_json::Value| {
            serde_json::json!({"packages": {"node_modules/cli": {"hasInstallScript": true, "optional": optional, "os": os}}})
                .to_string()
        };
        let platform = NpmPlatform::host();
        let host = platform.os;
        let (excluding, matching) = (
            serde_json::json!([format!("!{host}")]),
            serde_json::json!([host]),
        );
        let none = serde_json::json!(null);
        let cases = [
            ("optional, omitted", lock(true, none.clone()), true, true),
            (
                "optional, not omitted",
                lock(true, none.clone()),
                false,
                false,
            ),
            ("required, omitted", lock(false, none), true, false),
            (
                "optional, os excludes host",
                lock(true, excluding.clone()),
                false,
                true,
            ),
            (
                "optional, os matches host",
                lock(true, matching),
                false,
                false,
            ),
            (
                "required, os excludes host",
                lock(false, excluding),
                false,
                false,
            ),
        ];
        for (label, lock, omit_optional, accepted) in cases {
            let result = refuse_install_scripts(lock.as_bytes(), omit_optional, &platform);
            assert_eq!(result.is_ok(), accepted, "{label}: {result:?}");
        }
        // A container's CPU is unknown, so only another OS excuses a script there.
        for (field, name, accepted) in [
            ("os", "darwin", true),
            ("cpu", "x64", false),
            ("cpu", "arm64", false),
        ] {
            let lock = serde_json::json!({"packages": {"node_modules/cli": {"hasInstallScript": true, "optional": true, field: [name]}}});
            let result =
                refuse_install_scripts(lock.to_string().as_bytes(), false, &CONTAINER_PLATFORM);
            assert_eq!(result.is_ok(), accepted, "{name}: {result:?}");
        }
    }

    fn adapter_dirs(parent: &Path) -> Vec<String> {
        let mut dirs: Vec<String> = std::fs::read_dir(parent)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| !name.starts_with('.'))
            .collect();
        dirs.sort();
        dirs
    }

    /// An approved lock installs the pinned package's own bin, a later approved lock
    /// replaces the old version dir, and a lock no longer the current grant publishes nothing.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_plugin_install_succeeds_and_upgrades_on_a_lock_change() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (app, plugin_dir) = (tmp.path().join("app"), tmp.path().join("plugin"));
        let (root, pkg_dir) = (tmp.path().join("node"), plugin_dir.join("adapter"));
        let node_bin = root.join("bin").join("node");
        std::fs::create_dir_all(node_bin.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&pkg_dir).unwrap();
        // Declared, so the orphan sweep leaves its versions to `remove_unused_versions`.
        let installed = crate::plugin::plugins_dir_in(&app).join("acme");
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(
            installed.join("aoe-plugin.toml"),
            "id = \"acme\"\nname = \"Acme\"\nversion = \"1.0.0\"\napi_version = 37\n\
             capabilities = [\"acp.agent.provide\"]\n\
             [[agent_integrations]]\ntool = \"acme-agent\"\n\
             [agent_integrations.acp]\nid = \"acme-agent\"\ndisplay_name = \"Acme\"\n\
             failure_policy = \"refuse\"\n\
             [agent_integrations.acp.proxy]\ncommand = \"bin/proxy\"\n\
             protocol_version = 2\nprimitive_schema_version = 4\n\
             [agent_integrations.acp.adapter]\nupstream_package = \"up\"\n\
             upstream_pin = \"1.0.0\"\npackage_dir = \"adapter\"\n",
        )
        .unwrap();
        let fake_npm = "#!/bin/sh\nmkdir -p node_modules/up/dist\ntouch node_modules/up/dist/x.js\n\
            echo '{\"name\":\"up\",\"version\":\"1.0.0\",\"bin\":{\"up\":\"dist/x.js\"}}' > node_modules/up/package.json\n";
        std::fs::write(&node_bin, fake_npm).unwrap();
        std::fs::set_permissions(&node_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let npm_cli = root.join("lib/node_modules/npm/bin/npm-cli.js");
        std::fs::create_dir_all(npm_cli.parent().unwrap()).unwrap();
        std::fs::write(&npm_cli, b"").unwrap();
        let node = ResolvedNode {
            path: node_bin,
            version: "v99.0.0".to_string(),
            source: NodeSource::Bundled,
        };
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"dependencies": {"up": "1.0.0"}}"#,
        )
        .unwrap();
        let mut adapter = PluginAdapter {
            plugin_id: "acme".into(),
            plugin_dir: plugin_dir.clone(),
            agent_id: "acme-agent".into(),
            binary: "up".into(),
            args: Vec::new(),
            upstream_package: "up".into(),
            upstream_pin: "1.0.0".into(),
            package_dir: "adapter".into(),
            agent_cli: None,
            granted_digest: None,
        };
        let write_lock = |integrity: &str| {
            let lock = serde_json::json!({"lockfileVersion": 3, "packages": {
                "": {"dependencies": {"up": "1.0.0"}},
                "node_modules/up": {"version": "1.0.0", "integrity": integrity, "bin": {"up": "dist/x.js"},
                    "resolved": "https://registry.npmjs.org/up/-/up-1.0.0.tgz"}}});
            std::fs::write(pkg_dir.join("package-lock.json"), lock.to_string()).unwrap();
            adapter_lock::inputs_digest(&adapter_lock::read_inputs(&plugin_dir, "adapter").unwrap())
        };
        let mut install_with = |integrity: &str| {
            let digest = write_lock(integrity);
            install_plugin(&app, &node, &adapter, &digest, None, || {
                Some(digest.clone())
            })
            .unwrap();
            adapter.granted_digest = Some(digest.clone());
            let bin = adapter.installed_bin(&app).expect("installed");
            assert!(bin.ends_with("dist/x.js"));
            (adapter.parent(&app).unwrap(), digest)
        };
        let (parent, _) = install_with("sha512-a");
        let first = adapter_dirs(&parent);
        let (_, current) = install_with("sha512-b");
        let second = adapter_dirs(&parent);
        assert_eq!((first.len(), second.len()), (1, 1));
        assert_ne!(first, second, "the old version dir was not replaced");

        // A stale approval snapshot: the inputs match it, but the grant has moved on.
        let stale = write_lock("sha512-c");
        let result = install_plugin(&app, &node, &adapter, &stale, None, || {
            Some(current.clone())
        });
        assert!(
            matches!(result, Err(AdapterError::LockMismatch(_))),
            "{result:?}"
        );
        assert_eq!(
            adapter_dirs(&parent),
            second,
            "the current version must stay"
        );

        // An operation holds the grant lock, then rolls its new grant back.
        let approved = std::sync::Mutex::new(stale.clone());
        let operation = lock_grant(&app).unwrap();
        std::thread::scope(|scope| {
            let (contended, waiting) = std::sync::mpsc::channel();
            let (app, node, adapter, stale, approved) = (&app, &node, &adapter, &stale, &approved);
            let install = scope.spawn(move || {
                let _observer = crate::session::observe_lock_contention_for_test(contended);
                install_plugin(app, node, adapter, stale, None, || {
                    Some(approved.lock().unwrap().clone())
                })
            });
            let waits_for = waiting.recv_timeout(std::time::Duration::from_secs(10));
            assert_eq!(waits_for, Ok(app.join(GRANT_LOCK)));
            *approved.lock().unwrap() = current.clone();
            drop(operation);
            let result = install.join().unwrap();
            assert!(
                matches!(result, Err(AdapterError::LockMismatch(_))),
                "{result:?}"
            );
        });
        assert_eq!(
            adapter_dirs(&parent),
            second,
            "the rollback kept its version"
        );

        // Stop while waiting to publish must not wait for a sandbox switch or replace the version.
        let operation = lock_grant(&app).unwrap();
        std::thread::scope(|scope| {
            let (contended, waiting) = std::sync::mpsc::channel();
            let (done, completed) = std::sync::mpsc::channel();
            let (app, node, adapter, stale) = (&app, &node, &adapter, &stale);
            let cancel = CancellationToken::new();
            let worker_cancel = cancel.clone();
            let install = scope.spawn(move || {
                INSTALL_WAIT.set(Some(contended));
                let result = install_plugin_with_cancel(
                    app,
                    node,
                    adapter,
                    stale,
                    Some(std::time::Duration::from_secs(10)),
                    || Some(stale.clone()),
                    &worker_cancel,
                );
                _ = done.send(result);
            });
            let waited_for = waiting.recv_timeout(std::time::Duration::from_secs(5));
            cancel.cancel();
            let before_release = completed.recv_timeout(std::time::Duration::from_secs(3));
            drop(operation);
            install.join().unwrap();
            assert!(
                matches!(before_release, Ok(Err(AdapterError::Cancelled))),
                "installer did not cancel before grant release: {before_release:?}"
            );
            assert_eq!(waited_for, Ok("grant"));
        });
        assert_eq!(adapter_dirs(&parent), second);

        // The plugin is turned off while npm runs, with its approval unchanged.
        let _app = crate::session::test_support::isolate_app_dir();
        let digest = write_lock("sha512-d");
        let entry = crate::session::PluginConfig {
            grant: serde_json::from_value(serde_json::json!({
                "manifest_hash": "sha256:0",
                "adapter_digests": {"acme-agent": digest},
                "granted_at": "2026-01-01T00:00:00Z",
            }))
            .unwrap(),
            ..Default::default()
        };
        crate::session::config::update_config(|c| c.plugins.insert("acme".into(), entry)).unwrap();
        assert_eq!(approved_digest("acme", "acme-agent"), Some(digest.clone()));
        let gated = fake_npm.replacen(
            '\n',
            &format!(
                "\ncd_to='{}'; : > \"$cd_to/staging\"; while [ ! -e \"$cd_to/go\" ]; do sleep 0.01; done\n",
                tmp.path().display()
            ),
            1,
        );
        std::fs::write(&node.path, gated).unwrap();
        std::thread::scope(|scope| {
            let (app, node, adapter, digest) = (&app, &node, &adapter, &digest);
            let install = scope.spawn(move || {
                install_plugin(app, node, adapter, digest, None, || {
                    approved_digest("acme", "acme-agent")
                })
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !tmp.path().join("staging").exists() {
                assert!(std::time::Instant::now() < deadline, "npm did not start");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            crate::session::config::update_config(|c| {
                c.plugins.get_mut("acme").unwrap().enabled = false
            })
            .unwrap();
            std::fs::write(tmp.path().join("go"), "").unwrap();
            let result = install.join().unwrap();
            assert!(
                matches!(result, Err(AdapterError::LockMismatch(_))),
                "{result:?}"
            );
        });
        assert_eq!(adapter_dirs(&parent), second, "a disabled plugin published");
    }

    /// A bounded install kills npm's whole process group past its timeout, a lifecycle
    /// script's child included, and leaves no staging dir.
    #[cfg(unix)]
    #[test]
    fn install_kills_npm_past_its_timeout() {
        use std::os::unix::fs::PermissionsExt;
        struct KillOnDrop(i32);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                unsafe { libc::kill(self.0, libc::SIGKILL) };
            }
        }
        let gone = |pid: i32| {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let stat = String::from_utf8_lossy(&out.stdout);
            stat.trim().is_empty() || stat.trim_start().starts_with('Z')
        };

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("node");
        let node_bin = root.join("bin").join("node");
        let pid_file = tmp.path().join("grandchild.pid");
        std::fs::create_dir_all(node_bin.parent().unwrap()).unwrap();
        std::fs::write(
            &node_bin,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&node_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let npm_cli = root.join("lib/node_modules/npm/bin/npm-cli.js");
        std::fs::create_dir_all(npm_cli.parent().unwrap()).unwrap();
        std::fs::write(&npm_cli, b"").unwrap();
        let node = ResolvedNode {
            path: node_bin,
            version: "v99.0.0".to_string(),
            source: NodeSource::Bundled,
        };
        let app_dir = tmp.path().join("app");
        let limit = std::time::Duration::from_secs(2);
        let started = std::time::Instant::now();
        let result = install(&app_dir, &node, "codex-acp", Some(limit));
        let grandchild: i32 = std::fs::read_to_string(&pid_file)
            .expect("the fake npm started its child before the timeout")
            .trim()
            .parse()
            .unwrap();
        let _reap = KillOnDrop(grandchild);
        assert!(
            matches!(result, Err(AdapterError::NpmTimedOut(d)) if d == limit),
            "{result:?}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !gone(grandchild) {
            assert!(
                std::time::Instant::now() < deadline,
                "grandchild {grandchild} outlived the install timeout"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let staged: Vec<_> = std::fs::read_dir(bundled_adapters_dir(&app_dir).join("codex-acp"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name() != ".install.lock")
            .collect();
        assert!(staged.is_empty(), "{staged:?}");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    #[serial_test::serial]
    async fn dropping_the_install_owner_stops_npm_without_cancelling_other_waiters() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        fn child_running(pid: u32) -> bool {
            crate::process::process_executing(pid)
                .unwrap_or_else(|_| crate::process::worker::is_pid_alive(pid))
        }

        // If a regression fails the assertion, let the original fixture finish rather
        // than leaving a sleeping process (or making runtime shutdown wait for its timeout).
        struct ReleaseFixture {
            release: PathBuf,
            pid_file: PathBuf,
        }
        impl Drop for ReleaseFixture {
            fn drop(&mut self) {
                _ = std::fs::write(&self.release, b"");
                if let Ok(pid) = std::fs::read_to_string(&self.pid_file) {
                    if let Ok(pid) = pid.trim().parse::<u32>() {
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        while child_running(pid) && std::time::Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                }
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("app");
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let node = bin.join("node");
        let npm = bin.join("npm");
        let pid_file = temp.path().join("npm-child.pid");
        let started = temp.path().join("started");
        let release = temp.path().join("release");
        let _release = ReleaseFixture {
            release: release.clone(),
            pid_file: pid_file.clone(),
        };
        let quote = |path: &Path| shell_words::quote(path.to_str().unwrap()).into_owned();
        std::fs::write(&node, "#!/bin/sh\nprintf 'v99.0.0\\n'\n").unwrap();
        std::fs::write(
            &npm,
            format!(
                r#"#!/bin/sh
set -eu
if mkdir {started} 2>/dev/null; then
    sleep 30 &
    child=$!
    printf '%s\n' "$child" > {pid_file}
    while [ ! -e {release} ]; do sleep 0.05; done
    kill "$child" 2>/dev/null || true
    wait "$child" 2>/dev/null || true
    exit 1
fi
mkdir -p node_modules/.bin
printf '#!/bin/sh\nexit 0\n' > node_modules/.bin/codex-acp
chmod +x node_modules/.bin/codex-acp
"#,
                started = quote(&started),
                pid_file = quote(&pid_file),
                release = quote(&release)
            ),
        )
        .unwrap();
        for path in [&node, &npm] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old_path)))
                .unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("AOE_ACP_NODE", node)])
            .and_set("PATH", path);

        let launch = || {
            let app = app.clone();
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                entered_tx.send(()).unwrap();
                ensure(
                    &app,
                    &AdapterRef::Core("codex-acp"),
                    Some(Duration::from_secs(30)),
                )
                .await
            });
            (task, entered)
        };
        let (mut owner, entered) = launch();
        entered.await.unwrap();
        let child = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&pid_file) {
                    if let Ok(pid) = pid.trim().parse::<u32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the owning install has actually started npm");
        assert!(child_running(child));

        // A waiter has polled ensure behind the active owner's serial lock.
        let (unwanted, entered) = launch();
        entered.await.unwrap();
        unwanted.abort();
        assert!(matches!(unwanted.await, Err(error) if error.is_cancelled()));
        // The process runner polls its cancellation on a blocking thread. Retain
        // an observation window well beyond its 25 ms poll interval before aborting
        // the owner, so a shared cancellation signal cannot hide behind that abort.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut owner)
                .await
                .is_err(),
            "cancelling a waiter must not complete the owning install"
        );
        assert!(
            child_running(child),
            "cancelling a waiter must not stop another install"
        );
        assert!(!owner.is_finished());

        let (mut wanted, entered) = launch();
        entered.await.unwrap();
        assert!(
            !wanted.is_finished(),
            "the second wanted install is waiting for its turn"
        );
        owner.abort();
        assert!(matches!(owner.await, Err(error) if error.is_cancelled()));
        let outcome = tokio::time::timeout(Duration::from_secs(10), &mut wanted).await;
        if outcome.is_err() {
            // Complete both fixture jobs before restoring the environment, even on red.
            std::fs::write(&release, b"").unwrap();
            _ = wanted.await;
        }
        outcome
            .expect("a wanted install should proceed without waiting for the abandoned npm timeout")
            .unwrap()
            .expect("the wanted install completes");
        assert!(!child_running(child), "the abandoned npm child still runs");
        assert!(installation_is_current(&app, "codex-acp"));
        let parent = bundled_adapters_dir(&app).join("codex-acp");
        assert!(std::fs::read_dir(parent)
            .unwrap()
            .flatten()
            .all(|entry| !entry.file_name().to_string_lossy().starts_with(".tmp.")));
    }

    #[cfg(unix)]
    fn lock_test_node(root: &Path) -> ResolvedNode {
        use std::os::unix::fs::PermissionsExt;
        let node_bin = root.join("bin/node");
        std::fs::create_dir_all(node_bin.parent().unwrap()).unwrap();
        std::fs::write(
            &node_bin,
            "#!/bin/sh\nset -eu\nmkdir -p node_modules/.bin\nprintf '#!/bin/sh\\nexit 0\\n' > node_modules/.bin/codex-acp\nchmod +x node_modules/.bin/codex-acp\n",
        )
        .unwrap();
        std::fs::set_permissions(&node_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let npm_cli = root.join("lib/node_modules/npm/bin/npm-cli.js");
        std::fs::create_dir_all(npm_cli.parent().unwrap()).unwrap();
        std::fs::write(npm_cli, b"").unwrap();
        ResolvedNode {
            path: node_bin,
            version: "v99.0.0".to_string(),
            source: NodeSource::Bundled,
        }
    }

    #[cfg(unix)]
    fn lock_test_build(parent: PathBuf) -> VersionBuild<'static> {
        VersionBuild {
            binary: "codex-acp",
            parent,
            digest: "0123456789abcdef".into(),
            files: vec![],
            npm_flags: &[],
        }
    }

    #[cfg(unix)]
    fn install_lock_test_version(
        installing: &std::sync::Mutex<()>,
        build: &VersionBuild<'_>,
        node: &ResolvedNode,
        cancel: &CancellationToken,
    ) -> Result<bool, AdapterError> {
        build_version_with_mutex(
            installing,
            build,
            node,
            Some(std::time::Duration::from_secs(10)),
            cancel,
            || false,
            |staged| {
                if staged.join("node_modules/.bin/codex-acp").is_file() {
                    Ok(None)
                } else {
                    Err(AdapterError::BinaryMissing(build.binary.into()))
                }
            },
        )
    }

    /// The abandoned build holds the local serial gate while another open file
    /// description owns its install lock. Cancelling it must let a wanted build
    /// for a different directory publish without releasing that external lock.
    #[cfg(unix)]
    #[test]
    fn cancelled_install_releases_serial_gate_while_install_file_is_locked() {
        use std::sync::{mpsc, Mutex, TryLockError};
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let node = lock_test_node(&temp.path().join("node"));
        let abandoned = lock_test_build(temp.path().join("abandoned"));
        let (entered_tx, entered_rx) = mpsc::channel();
        let wanted = lock_test_build(temp.path().join("wanted"));
        let installing = Mutex::new(());
        let cancel = CancellationToken::new();
        let wanted_cancel = CancellationToken::new();

        std::thread::scope(|scope| {
            let held = lock_install(&abandoned.parent, None).unwrap();
            let probe = std::fs::OpenOptions::new()
                .write(true)
                .open(abandoned.parent.join(".install.lock"))
                .unwrap();
            assert!(matches!(
                probe.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            let (abandoned_tx, abandoned_rx) = mpsc::channel();
            let (serial, first_build, node_ref, first_cancel) =
                (&installing, &abandoned, &node, &cancel);
            let first = scope.spawn(move || {
                INSTALL_WAIT.set(Some(entered_tx));
                _ = abandoned_tx.send(install_lock_test_version(
                    serial,
                    first_build,
                    node_ref,
                    first_cancel,
                ));
            });
            let entered = entered_rx.recv_timeout(Duration::from_secs(5));
            let held_serial = matches!(installing.try_lock(), Err(TryLockError::WouldBlock));

            cancel.cancel();
            let abandoned_before_release = abandoned_rx.recv_timeout(Duration::from_secs(3));
            let (wanted_tx, wanted_rx) = mpsc::channel();
            let (wanted_build, wanted_token) = (&wanted, &wanted_cancel);
            let second = scope.spawn(move || {
                _ = wanted_tx.send(install_lock_test_version(
                    serial,
                    wanted_build,
                    node_ref,
                    wanted_token,
                ));
            });
            let wanted_before_release = wanted_rx.recv_timeout(Duration::from_secs(5));
            let published_before_release = wanted
                .parent
                .join(&wanted.digest)
                .join("node_modules/.bin/codex-acp")
                .is_file();

            // Release and join even on red before asserting, so a failed
            // regression cannot strand an installer or hang the test runtime.
            drop(held);
            first.join().unwrap();
            second.join().unwrap();
            assert!(
                entered == Ok("file") && held_serial,
                "the owner did not reach the contended lock"
            );
            assert!(
                matches!(abandoned_before_release, Ok(Err(AdapterError::Cancelled))),
                "abandoned install did not cancel before external lock release: {abandoned_before_release:?}"
            );
            assert!(
                matches!(wanted_before_release, Ok(Ok(true))) && published_before_release,
                "wanted install did not publish before external lock release: {wanted_before_release:?}"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_install_does_not_wait_for_the_serial_gate() {
        use std::sync::{mpsc, Mutex};
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let node = lock_test_node(&temp.path().join("node"));
        let build = lock_test_build(temp.path().join("abandoned"));
        let installing = Mutex::new(());
        let cancel = CancellationToken::new();

        std::thread::scope(|scope| {
            let held = installing.lock().unwrap();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (result_tx, result_rx) = mpsc::channel();
            let (serial, build_ref, node_ref, token) = (&installing, &build, &node, &cancel);
            let worker = scope.spawn(move || {
                INSTALL_WAIT.set(Some(entered_tx));
                _ = result_tx.send(install_lock_test_version(
                    serial, build_ref, node_ref, token,
                ));
            });
            let entered = entered_rx.recv_timeout(Duration::from_secs(5));
            cancel.cancel();
            let before_release = result_rx.recv_timeout(Duration::from_secs(3));

            drop(held);
            worker.join().unwrap();
            assert_eq!(entered, Ok("serial"), "installer never contended");
            assert!(
                matches!(before_release, Ok(Err(AdapterError::Cancelled))),
                "installer waited for serial gate after cancellation: {before_release:?}"
            );
        });
    }

    /// An install removes an old version only once no runner holds its lease,
    /// and never a concurrent install's staging dir.
    #[test]
    #[serial_test::serial]
    fn old_versions_go_once_no_runner_leases_them() {
        let _app = crate::session::test_support::isolate_app_dir();
        let app_dir = crate::session::get_app_dir().unwrap();
        let binary = "claude-agent-acp";
        let parent = bundled_adapters_dir(&app_dir).join(binary);
        let version = |name: &str| {
            let dir = parent.join(name);
            std::fs::create_dir_all(dir.join("node_modules/.bin")).unwrap();
            std::fs::write(dir.join(DIGEST_FILE), name).unwrap();
            dir
        };
        let (current, leased, unused) = (version("current"), version("leased"), version("unused"));
        let staging = parent.join(".tmp.999");
        std::fs::create_dir_all(&staging).unwrap();
        // A version without a lease file yet still can't be leased into a removal.
        assert!(hold_version_lease(&leased).is_err(), "no lease file");
        std::fs::write(leased.join(LEASE_FILE), b"").unwrap();
        let lease = hold_version_lease(&leased).expect("a runner leases its version");

        remove_unused_versions(&parent, &current);
        sweep_stale(&parent);
        assert!(current.exists() && leased.exists() && staging.exists());
        assert!(!unused.exists());

        drop(lease);
        remove_unused_versions(&parent, &current);
        assert!(!leased.exists());
        assert!(
            hold_version_lease(&leased).is_err(),
            "a removed version must not start"
        );
    }

    /// A version removed and reinstalled between opening the lease file and locking it must
    /// not leave the runner holding the unlinked old file.
    #[cfg(unix)]
    #[test]
    fn lease_survives_a_same_dir_reinstall_between_open_and_lock() {
        let dir = tempfile::tempdir().unwrap();
        let version = dir.path().join("1.0.0");
        let install = || {
            std::fs::create_dir_all(&version).unwrap();
            std::fs::write(version.join(DIGEST_FILE), "d").unwrap();
            std::fs::write(version.join(LEASE_FILE), b"").unwrap();
        };
        install();
        let cleanup = std::fs::OpenOptions::new()
            .write(true)
            .open(version.join(LEASE_FILE))
            .unwrap();
        cleanup.lock().unwrap();
        let mut cleanup = Some(cleanup);

        let lease = hold_version_lease_after(&version, || {
            if let Some(held) = cleanup.take() {
                std::fs::remove_dir_all(&version).unwrap();
                install();
                drop(held);
            }
        })
        .unwrap();

        let current = std::fs::OpenOptions::new()
            .write(true)
            .open(version.join(LEASE_FILE))
            .unwrap();
        assert!(
            current.try_lock().is_err(),
            "the lease must protect the reinstalled version"
        );
        drop(lease);
    }

    /// Uninstalling a plugin keeps a version a runner leases and removes the rest.
    #[test]
    #[serial_test::serial]
    fn uninstall_sweep_keeps_a_leased_plugin_version() {
        let _app = crate::session::test_support::isolate_app_dir();
        let app_dir = crate::session::get_app_dir().unwrap();
        let root = plugin_adapters_dir(&app_dir, "acme").unwrap();
        let parent = root.join("acme-agent").join("zeta-acp");
        let version = |name: &str| {
            let dir = parent.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(DIGEST_FILE), name).unwrap();
            std::fs::write(dir.join(LEASE_FILE), b"").unwrap();
            dir
        };
        let (leased, unused) = (version("leased"), version("unused"));
        std::fs::write(parent.join(".install.lock"), b"").unwrap();
        let lease = hold_version_lease(&leased).unwrap();

        remove_uninstalled_plugin_adapters(&app_dir, "acme");
        assert!(leased.exists() && !unused.exists());

        drop(lease);
        remove_uninstalled_plugin_adapters(&app_dir, "acme");
        assert!(!root.exists());
    }

    /// A lock file unlinked while held (an uninstall) is not trusted: the next acquire
    /// reopens the file at the path.
    #[test]
    fn lock_install_reopens_a_lock_file_removed_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("zeta-acp");
        let first = lock_install(&parent, None).unwrap();
        let path = parent.join(".install.lock");
        std::fs::remove_file(&path).unwrap();
        assert!(!lock_is_current(&first, &path));

        let second = lock_install(&parent, None).unwrap();
        assert!(lock_is_current(&second, &path));
        assert!(!lock_is_current(&first, &path));
    }

    /// Cleanup holding a lock file that was unlinked and replaced removes nothing.
    #[test]
    fn cleanup_skips_a_dir_whose_lock_file_was_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("zeta-acp");
        let old = lock_install(&parent, None).unwrap();
        std::fs::remove_file(parent.join(".install.lock")).unwrap();
        let _new = lock_install(&parent, None).unwrap();

        assert!(!clean_locked_binary_dir(&parent, &old, ()));
        assert!(parent.exists());
    }

    /// The sweep keeps what an installed plugin declares and clears what an update or an
    /// uninstall left: a renamed agent, another binary, a dropped adapter, a gone plugin.
    #[test]
    #[serial_test::serial]
    fn sweep_removes_only_undeclared_adapters() {
        let _app = crate::session::test_support::isolate_app_dir();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        crate::session::test_support::install_zeta_acp_plugin(
            "[agent_integrations.acp.adapter]\nupstream_package = \"@acme/zeta\"\n\
             upstream_pin = \"1.0.0\"\npackage_dir = \"adapter\"\n",
        );
        let app_dir = crate::session::get_app_dir().unwrap();
        let version = |[id, agent, binary]: [&str; 3]| {
            let parent = plugin_adapters_dir(&app_dir, id)
                .unwrap()
                .join(agent)
                .join(binary);
            let dir = parent.join("v");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(LEASE_FILE), b"").unwrap();
            std::fs::write(dir.join(DIGEST_FILE), id).unwrap();
            std::fs::write(parent.join(".install.lock"), b"").unwrap();
            dir
        };
        let declared = version(["aoe.zeta", "zeta", "zeta"]);
        let renamed = version(["aoe.zeta", "old-zeta", "zeta"]);
        let rebuilt = version(["aoe.zeta", "zeta", "old-zeta"]);
        let gone = version(["gone", "a", "b"]);
        // An update moved its tree aside: config lists it, with no manifest to read.
        let updating = version(["updating", "a", "b"]);
        crate::session::update_config(|config| {
            config.plugins.insert("updating".into(), Default::default())
        })
        .unwrap();
        let lease = hold_version_lease(&gone).unwrap();

        sweep_orphaned_plugin_adapters(&app_dir);
        assert!(declared.exists() && updating.exists());
        assert!(!renamed.exists() && !rebuilt.exists());
        assert!(gone.exists(), "a leased orphan stays");

        drop(lease);
        // An update that drops the adapter, before and after it commits.
        crate::session::test_support::install_zeta_acp_plugin("");
        let backup = crate::plugin::plugins_dir_in(&app_dir).join("aoe.zeta.bak");
        std::fs::create_dir(&backup).unwrap();
        sweep_orphaned_plugin_adapters(&app_dir);
        assert!(declared.exists(), "the update can still roll back");
        let config = app_dir.join("config.toml");
        let saved = std::fs::read(&config).unwrap();
        std::fs::write(&config, "not toml [").unwrap();
        sweep_orphaned_plugin_adapters(&app_dir);
        assert!(declared.exists(), "an unreadable config hides the rollback");
        std::fs::write(&config, saved).unwrap();
        std::fs::remove_dir(&backup).unwrap();
        let marker = app_dir.join(crate::plugin::install::RECOVERY_MARKER);
        std::fs::write(&marker, "").unwrap();
        sweep_orphaned_plugin_adapters(&app_dir);
        assert!(declared.exists(), "a pending recovery");
        std::fs::remove_file(&marker).unwrap();
        let operation = crate::session::try_acquire_storage_flock(
            &app_dir,
            crate::plugin::install::OPERATION_LOCK,
        )
        .unwrap();
        assert!(operation.is_some());
        sweep_orphaned_plugin_adapters(&app_dir);
        assert!(declared.exists(), "a running plugin operation");
        drop(operation);
        sweep_orphaned_plugin_adapters(&app_dir);
        assert!(!gone.exists() && !declared.exists() && updating.exists());
    }

    /// The sweep, which an uninstall runs too, skips a binary dir whose install lock is held
    /// instead of waiting on it.
    #[test]
    #[serial_test::serial]
    fn sweep_skips_a_binary_dir_with_a_held_install_lock() {
        let _app = crate::session::test_support::isolate_app_dir();
        let app_dir = crate::session::get_app_dir().unwrap();
        let parent = plugin_adapters_dir(&app_dir, "gone")
            .unwrap()
            .join("a")
            .join("b");
        let version = parent.join("v");
        std::fs::create_dir_all(&version).unwrap();
        std::fs::write(version.join(LEASE_FILE), b"").unwrap();
        std::fs::write(version.join(DIGEST_FILE), "v").unwrap();
        let held = lock_install(&parent, None).unwrap();

        sweep_orphaned_plugin_adapters(&app_dir);
        assert!(version.exists(), "a busy dir is left for a later sweep");

        drop(held);
        sweep_orphaned_plugin_adapters(&app_dir);
        assert!(!version.exists());
    }

    /// Every relative import reachable from an in-tree adapter's entry must be
    /// in its `sources`, or the installed copy dies at import time while its
    /// digest still reports itself current (#5834).
    #[test]
    fn bundled_sources_cover_every_relative_import() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../acp-worker");
        for adapter in BUNDLED_ADAPTERS.iter().filter(|a| a.entry.is_some()) {
            let entry = adapter.entry.unwrap();
            let listed: Vec<&str> = adapter.sources.iter().map(|(path, _)| *path).collect();
            let dir = root.join(adapter.binary);
            let mut pending = vec![entry.to_string()];
            let mut visited: Vec<String> = Vec::new();
            while let Some(source) = pending.pop() {
                if visited.contains(&source) {
                    continue;
                }
                assert!(
                    listed.contains(&source.as_str()),
                    "{} reaches {source} but does not list it in `sources`",
                    adapter.binary
                );
                let path = dir.join(&source);
                let text = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("{}: read {}: {e}", adapter.binary, path.display()));
                pending.extend(relative_imports(&text, &source));
                visited.push(source);
            }
        }
    }

    /// Relative import specifiers in `source`, resolved against the importing
    /// file's path so a nested module maps onto the same key `sources` uses.
    fn relative_imports(source: &str, importer: &str) -> Vec<String> {
        let base = Path::new(importer).parent().unwrap_or(Path::new(""));
        let mut found = Vec::new();
        for needle in ["from \"", "import \""] {
            let mut rest = source;
            while let Some(start) = rest.find(needle) {
                rest = &rest[start + needle.len()..];
                let Some(end) = rest.find('"') else { break };
                let specifier = &rest[..end];
                rest = &rest[end..];
                if !specifier.starts_with("./") && !specifier.starts_with("../") {
                    continue;
                }
                found.push(normalise(&base.join(specifier)));
            }
        }
        found
    }

    fn normalise(path: &Path) -> String {
        let mut parts: Vec<std::ffi::OsString> = Vec::new();
        for component in path.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    parts.pop();
                }
                other => parts.push(other.as_os_str().to_os_string()),
            }
        }
        parts
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
    }

    #[test]
    fn connectors_are_named_by_the_agent_they_connect() {
        for (binary, label) in [
            ("claude-agent-acp", "the Claude Code connector"),
            ("pi-acp", "the pi connector"),
            ("aoe-agent", "the aoe-agent connector"),
        ] {
            assert_eq!(connector_label(binary), label);
        }
    }

    #[test]
    fn claude_pin_satisfies_startup_floor() {
        let manifest: serde_json::Value =
            serde_json::from_slice(lookup("claude-agent-acp").unwrap().package_json).unwrap();
        let pinned = manifest["dependencies"]["@agentclientprotocol/claude-agent-acp"]
            .as_str()
            .expect("pinned claude-agent-acp version");
        let pinned = semver::Version::parse(pinned).expect("pin must be exact semver");
        let floor =
            semver::Version::parse(crate::acp::agent_compat::CLAUDE_AGENT_ACP_MIN_VERSION).unwrap();
        assert!(
            pinned >= floor,
            "pinned claude-agent-acp {pinned} is below the startup floor {floor}; \
             bump acp-worker/adapters/claude-agent-acp/package.json"
        );
    }

    #[cfg(unix)]
    #[test]
    fn agent_cli_env_resolves_a_relative_path_entry_against_the_cwd() {
        let project = tempfile::tempdir().unwrap();
        let bin = project.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin).unwrap();
        crate::session::test_support::write_stub_adapter(&bin, "aoe-relative-path-cli");
        let cli = AgentCli {
            binary: Cow::Borrowed("aoe-relative-path-cli"),
            env: Cow::Borrowed("AOE_RELATIVE_PATH_CLI"),
            display_name: Cow::Borrowed("Relative CLI"),
        };
        let environment = [("PATH".to_string(), "node_modules/.bin".to_string())];
        let (_, found) = agent_cli_env(&cli, &environment, project.path()).unwrap();
        assert_eq!(found, bin.join("aoe-relative-path-cli"));
        assert!(agent_cli_env(&cli, &environment, Path::new("/")).is_err());
        assert!(has_relative_path_entry(&environment));
        assert!(!has_relative_path_entry(&[(
            "PATH".into(),
            "/usr/bin".into()
        )]));
    }
}
