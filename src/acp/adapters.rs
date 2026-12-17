use std::path::{Path, PathBuf};

use thiserror::Error;
use tracing::{debug, info, warn};

use crate::acp::node::{NodeSource, ResolvedNode};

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

pub struct AgentCli {
    pub binary: &'static str,
    /// The variable that points the adapter at the CLI.
    pub env: &'static str,
    pub display_name: &'static str,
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
            binary: "claude",
            env: "CLAUDE_CODE_EXECUTABLE",
            display_name: "Claude Code",
        }),
    },
    BundledAdapter {
        binary: "codex-acp",
        package_json: include_bytes!("../../acp-worker/adapters/codex-acp/package.json"),
        package_lock: include_bytes!("../../acp-worker/adapters/codex-acp/package-lock.json"),
        sources: &[],
        entry: None,
        agent_cli: Some(AgentCli {
            binary: "codex",
            env: "CODEX_PATH",
            display_name: "Codex CLI",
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
    BundledAdapter {
        binary: crate::acp::install_hints::AOE_AGENT_BINARY,
        package_json: include_bytes!("../../acp-worker/aoe-agent/package.json"),
        package_lock: include_bytes!("../../acp-worker/aoe-agent/package-lock.json"),
        sources: &[
            (
                "src/index.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/index.ts"),
            ),
            (
                "src/aoeMeta.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/aoeMeta.ts"),
            ),
            (
                "src/acpError.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/acpError.ts"),
            ),
            (
                "src/model.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/model.ts"),
            ),
            (
                "src/toolKind.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/toolKind.ts"),
            ),
            (
                "src/transport.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/transport.ts"),
            ),
            (
                "src/transcript.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/transcript.ts"),
            ),
            (
                "src/shell.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/shell.ts"),
            ),
            (
                "src/editTool.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/editTool.ts"),
            ),
            (
                "src/history.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/history.ts"),
            ),
            (
                "src/skills.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/skills.ts"),
            ),
            (
                "src/fileQueue.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/fileQueue.ts"),
            ),
            (
                "src/stepBudget.ts",
                include_bytes!("../../acp-worker/aoe-agent/src/stepBudget.ts"),
            ),
        ],
        entry: Some("src/index.ts"),
        agent_cli: None,
    },
];

/// The adapter `doctor --fix` installs when no `--adapter` is given.
pub const DEFAULT_ADAPTER: &str = "claude-agent-acp";

const DIGEST_FILE: &str = ".aoe-lock-digest";
/// Locked shared by each runner using a version dir, so an install removes
/// only versions nothing runs from.
const LEASE_FILE: &str = ".aoe-lease";

/// Staging and backup dirs older than this are assumed to be crash
/// leftovers and swept.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("`{0}` is not a bundled ACP adapter")]
    UnknownAdapter(String),
    #[error("no usable npm found for the resolved Node at {0}")]
    NpmUnavailable(PathBuf),
    #[error("npm ci exited with {0}")]
    NpmFailed(String),
    #[error("npm ci did not finish within {}s", .0.as_secs())]
    NpmTimedOut(std::time::Duration),
    #[error("adapter binary `{0}` missing after install")]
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
        display_name: &'static str,
        binary: &'static str,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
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

fn sha256_hex(bytes: &[u8]) -> String {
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
    static INSTALLING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serialized = INSTALLING.lock().unwrap_or_else(|p| p.into_inner());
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

    let parent = bundled_adapters_dir(app_dir).join(binary);
    std::fs::create_dir_all(&parent)?;
    // `aoe acp doctor --fix` and the Daemon can install at once.
    let install_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(".install.lock"))?;
    install_lock.lock()?;
    if installation_is_current(app_dir, binary) {
        return Ok(());
    }
    sweep_stale(&legacy_adapters_dir(app_dir));
    sweep_stale(&parent);

    // Build in a sibling temp dir, then publish by rename so readers never
    // see a half-built node_modules.
    let tmp = parent.join(format!(".tmp.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;

    std::fs::write(tmp.join("package.json"), adapter.package_json)?;
    std::fs::write(tmp.join("package-lock.json"), adapter.package_lock)?;
    for (path, contents) in adapter.sources {
        let target = tmp.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, contents)?;
    }

    let (program, args) = npm_ci_argv(node, adapter.agent_cli.is_some())
        .ok_or_else(|| AdapterError::NpmUnavailable(node.path.clone()))?;
    info!(
        target: "acp.adapters",
        adapter = binary,
        program = %program.display(),
        "installing bundled ACP adapter via npm ci"
    );
    let mut cmd = std::process::Command::new(&program);
    cmd.args(&args).current_dir(&tmp);
    // The npm CLI itself is `#!/usr/bin/env node`; make sure the resolved
    // node is reachable when it is not already on PATH.
    prepend_dir_to_path(&mut cmd, node.path.parent());
    let status = match timeout {
        // The Daemon's install: npm's output goes to the aoe log, not the Daemon's stdio.
        Some(limit) => crate::process::run_until_cancelled_process_group(
            &mut cmd,
            limit,
            &tokio_util::sync::CancellationToken::new(),
        )
        .map(|output| {
            let output = output.ok_or(AdapterError::NpmTimedOut(limit))?;
            log_npm_output(binary, &output);
            Ok(output.status)
        }),
        None => cmd.status().map(Ok),
    }
    .map_err(AdapterError::from)
    .and_then(std::convert::identity)
    .inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&tmp);
    })?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(AdapterError::NpmFailed(status.to_string()));
    }

    if let Some(entry) = adapter.entry {
        write_entry_wrapper(&tmp, binary, entry)?;
    }
    let produced = tmp.join("node_modules").join(".bin").join(binary);
    let produced = if cfg!(windows) {
        produced.with_extension("cmd")
    } else {
        produced
    };
    if !produced.is_file() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(AdapterError::BinaryMissing(binary.to_string()));
    }

    // Published with its lease, so cleanup never finds a live version without one.
    std::fs::write(tmp.join(LEASE_FILE), b"")?;
    // Completion marker, written last: an interrupted install never leaves
    // a matching digest behind.
    std::fs::write(
        tmp.join(DIGEST_FILE),
        format!("{}\n", install_digest(adapter)),
    )?;

    let final_dir = adapter_dir(app_dir, binary);
    // Anything here failed the digest check, so it is an incomplete install.
    let _ = std::fs::remove_dir_all(&final_dir);
    std::fs::rename(&tmp, &final_dir).inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&tmp);
    })?;
    info!(target: "acp.adapters", adapter = binary, "installed");
    remove_unused_versions(&parent, &final_dir);
    remove_legacy_install(app_dir, binary);
    Ok(())
}

/// Make `binary`'s pinned copy ready to launch, downloading Node first when
/// none can run it. The one install path: spawn, `doctor --fix` and `aoe
/// setup` all call it. Network steps are bounded by `timeout`.
pub async fn ensure(
    app_dir: &Path,
    binary: &'static str,
    timeout: Option<std::time::Duration>,
) -> Result<(), AdapterError> {
    static ENSURING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _serialized = ENSURING.lock().await;
    if runtime_is_ready(app_dir, binary) {
        return Ok(());
    }
    let sources = ships_sources(binary);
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
                adapter: binary.to_string(),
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
    let dir = app_dir.to_path_buf();
    tokio::task::spawn_blocking(move || install(&dir, &node, binary, timeout))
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

/// Why a Session start can't run `binary`'s pinned adapter, or `None` when it
/// can: from the prebuilt dir, or aoe's own install, which a start makes while
/// `auto_install` is on, once the agent CLI it drives is found.
pub fn pinned_launch_block(
    binary: &str,
    environment: &[(String, String)],
    auto_install: bool,
) -> Option<String> {
    if let Some(dir) = prebuilt_dir() {
        return (!dir.join(binary).is_file()).then(|| {
            format!(
                "`{binary}` isn't in AOE_ACP_ADAPTERS_DIR ({})",
                dir.display()
            )
        });
    }
    if let Err(error) = agent_cli_env(binary, environment) {
        return Some(error.to_string());
    }
    let installed =
        || crate::session::get_app_dir().is_ok_and(|dir| runtime_is_ready(&dir, binary));
    (!auto_install && !installed()).then(|| {
        format!(
            "aoe's copy of `{binary}` isn't installed, and acp.auto_install_adapters is off. \
             Install it with: aoe acp doctor --fix --adapter {binary}"
        )
    })
}

/// The `(variable, path)` that points `binary` at the user's agent CLI, or
/// `None` for an adapter that drives no external CLI. Looks on the PATH set in
/// `environment`, then the Daemon's PATH and node-manager dirs.
pub fn agent_cli_env(
    binary: &str,
    environment: &[(String, String)],
) -> Result<Option<(&'static str, PathBuf)>, AdapterError> {
    let Some(cli) = lookup(binary).and_then(|a| a.agent_cli.as_ref()) else {
        return Ok(None);
    };
    // A path the user set for the CLI wins over any lookup.
    if let Some((_, path)) = environment.iter().rev().find(|(key, _)| key == cli.env) {
        return Ok(Some((cli.env, PathBuf::from(path))));
    }
    // The Session's PATH comes first, as it would for the adapter's own lookup.
    let configured = environment
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .and_then(|(_, path)| which::which_in(cli.binary, Some(path), "/").ok());
    configured
        .or_else(|| crate::acp::acp_client::find_agent_binary(cli.binary))
        .map(|path| Some((cli.env, path)))
        .ok_or(AdapterError::AgentCliMissing {
            display_name: cli.display_name,
            binary: cli.binary,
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

/// Build the argv for `npm ci`, run from the target dir. `omit_optional`
/// skips the agent CLI an adapter's optional dependencies would bundle.
fn npm_ci_argv(node: &ResolvedNode, omit_optional: bool) -> Option<(PathBuf, Vec<String>)> {
    let ci_flags = || {
        let mut flags: Vec<String> = ["ci", "--no-audit", "--no-fund"].map(Into::into).into();
        if omit_optional {
            flags.push("--omit=optional".into());
        }
        flags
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

/// Hold a shared lease on the version dir `argv` runs from, for as long as the
/// returned file lives. `Ok(None)` for anything outside aoe's installs, and an
/// error once cleanup has removed the version, which then must not start.
pub fn hold_version_lease(
    app_dir: &Path,
    argv: &[String],
) -> std::io::Result<Option<std::fs::File>> {
    let root = bundled_adapters_dir(app_dir);
    let Some(version_dir) = argv.iter().find_map(|arg| {
        let rest = Path::new(arg).strip_prefix(&root).ok()?;
        let mut parts = rest.components();
        let (binary, version) = (parts.next()?, parts.next()?);
        Some(root.join(binary).join(version))
    }) else {
        return Ok(None);
    };
    // Never created here: a lease made inside a dir being removed would protect nothing.
    let lease = std::fs::OpenOptions::new()
        .write(true)
        .open(version_dir.join(LEASE_FILE))?;
    lease.lock_shared()?;
    // Cleanup may have held the lock through the removal this waited on.
    if !version_dir.join(DIGEST_FILE).is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} was removed", version_dir.display()),
        ));
    }
    Ok(Some(lease))
}

/// Remove the versions in `parent` other than `current` that no runner holds.
fn remove_unused_versions(parent: &Path, current: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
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
        // Held through the removal, so no runner can lease the version midway.
        if lease.try_lock().is_err() {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(&path) {
            warn!(target: "acp.adapters", path = %path.display(), %error, "failed to remove an old adapter version");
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
    fn aoe_agent_embeds_its_whole_src_dir_and_resolves_its_imports() {
        let adapter = lookup(crate::acp::install_hints::AOE_AGENT_BINARY).unwrap();
        let embedded: std::collections::BTreeSet<String> =
            adapter.sources.iter().map(|(p, _)| p.to_string()).collect();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("acp-worker/aoe-agent/src");
        let on_disk: std::collections::BTreeSet<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| format!("src/{}", e.unwrap().file_name().to_string_lossy()))
            .collect();
        assert_eq!(embedded, on_disk, "embedded sources differ from src/");

        for (path, bytes) in adapter.sources {
            for line in std::str::from_utf8(bytes).unwrap().lines() {
                let Some(rest) = line.split(" from \"./").nth(1) else {
                    continue;
                };
                let target = format!("src/{}", rest.split('"').next().unwrap());
                assert!(
                    embedded.contains(&target),
                    "{path} imports missing {target}"
                );
            }
        }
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

    #[test]
    fn npm_ci_argv_uses_bundled_npm_cli_when_present() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("node-v22.21.0");
        let node_bin = root.join("bin").join("node");
        std::fs::create_dir_all(node_bin.parent().unwrap()).unwrap();
        std::fs::write(&node_bin, b"node").unwrap();
        let npm_cli = root.join("lib/node_modules/npm/bin/npm-cli.js");
        std::fs::create_dir_all(npm_cli.parent().unwrap()).unwrap();
        std::fs::write(&npm_cli, b"npm").unwrap();

        let node = ResolvedNode {
            path: node_bin.clone(),
            version: "v22.21.0".to_string(),
            source: NodeSource::Bundled,
        };
        let (program, args) = npm_ci_argv(&node, true).unwrap();
        assert_eq!(program, node_bin);
        assert_eq!(args[0], npm_cli.to_string_lossy());
        assert_eq!(
            &args[1..],
            &["ci", "--no-audit", "--no-fund", "--omit=optional"]
        );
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
        let argv = [leased
            .join("node_modules/.bin")
            .join(binary)
            .to_string_lossy()
            .into_owned()];
        // A version without a lease file yet still can't be leased into a removal.
        assert!(
            hold_version_lease(&app_dir, &argv).is_err(),
            "no lease file"
        );
        std::fs::write(leased.join(LEASE_FILE), b"").unwrap();
        let lease = hold_version_lease(&app_dir, &argv)
            .unwrap()
            .expect("a runner leases its version");

        remove_unused_versions(&parent, &current);
        sweep_stale(&parent);
        assert!(current.exists() && leased.exists() && staging.exists());
        assert!(!unused.exists());

        drop(lease);
        remove_unused_versions(&parent, &current);
        assert!(!leased.exists());
        assert!(
            hold_version_lease(&app_dir, &argv).is_err(),
            "a removed version must not start"
        );
        let outside = ["/usr/bin/claude-agent-acp".to_string()];
        assert!(hold_version_lease(&app_dir, &outside).unwrap().is_none());
    }

    /// aoe 1.28's `doctor --fix` renames `adapters/<binary>` away and deletes it without
    /// taking a lease, so a leased version must live elsewhere.
    #[test]
    #[serial_test::serial]
    fn a_legacy_install_never_replaces_a_leased_version() {
        let _app = crate::session::test_support::isolate_app_dir();
        let app_dir = crate::session::get_app_dir().unwrap();
        let binary = "claude-agent-acp";
        touch_bin(&app_dir, binary);
        write_digest(&app_dir, binary);
        let bin = bundled_adapter_bin(&app_dir, binary).unwrap();
        let _lease = hold_version_lease(&app_dir, &[bin.to_string_lossy().into_owned()])
            .unwrap()
            .expect("a runner leases its version");

        // Spelled out, not taken from the code under test: 1.28 hardcodes this path.
        let legacy_root = app_dir.join("acp-worker/adapters");
        let legacy = legacy_root.join(binary);
        for pid in [1, 2] {
            let staged = legacy_root.join(format!("{binary}.tmp.{pid}"));
            std::fs::create_dir_all(staged.join("node_modules/.bin")).unwrap();
            std::fs::write(staged.join(DIGEST_FILE), "1.28\n").unwrap();
            if legacy.exists() {
                let backup = legacy_root.join(format!("{binary}.old.{pid}"));
                std::fs::rename(&legacy, &backup).unwrap();
                std::fs::remove_dir_all(&backup).unwrap();
            }
            std::fs::rename(&staged, &legacy).unwrap();
            assert!(bin.is_file(), "a running worker lost its files");
            assert!(installation_is_current(&app_dir, binary));
        }

        let worker = crate::process::worker_registry::WorkerRecord::new(
            "legacy-worker".into(),
            std::process::id(),
            app_dir.join("w.sock"),
            binary.into(),
            "claude".into(),
            app_dir.clone(),
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
        );
        crate::process::worker_registry::save(&worker).unwrap();
        remove_legacy_install(&app_dir, binary);
        assert!(legacy.exists(), "a worker may still run from it");
        crate::process::worker_registry::delete("legacy-worker").unwrap();
        remove_legacy_install(&app_dir, binary);
        assert!(!legacy.exists() && bin.is_file());
    }

    /// Every relative import reachable from an in-tree adapter's entry must be
    /// in its `sources`, or the installed copy dies at import time while its
    /// digest still reports itself current (#5834).
    #[test]
    fn bundled_sources_cover_every_relative_import() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("acp-worker");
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
    fn bundled_sources_are_all_embedded() {
        for adapter in BUNDLED_ADAPTERS.iter().filter(|a| a.entry.is_some()) {
            let entry = adapter.entry.unwrap();
            assert!(
                adapter.sources.iter().any(|(path, _)| *path == entry),
                "{}: entry {entry} is not among its own sources",
                adapter.binary
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn the_sessions_cli_wins_over_the_daemons() {
        let tmp = tempfile::tempdir().unwrap();
        let [session_bin, daemon_bin] = ["session", "daemon"].map(|dir| {
            let bin = tmp.path().join(dir);
            std::fs::create_dir(&bin).unwrap();
            crate::session::test_support::write_stub_adapter(&bin, "claude");
            bin
        });
        let _env =
            crate::session::test_support::isolate_home(tmp.path()).and_set("PATH", &daemon_bin);
        let path = session_bin.to_string_lossy().into_owned();
        let found = |environment: &[(&str, &str)]| {
            let environment: Vec<(String, String)> = environment
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            agent_cli_env("claude-agent-acp", &environment)
                .unwrap()
                .map(|(_, path)| path)
        };
        assert_eq!(found(&[]), Some(daemon_bin.join("claude")));
        assert_eq!(found(&[("PATH", &path)]), Some(session_bin.join("claude")));
        assert_eq!(
            found(&[("PATH", &path), ("CLAUDE_CODE_EXECUTABLE", "/opt/claude")]),
            Some(PathBuf::from("/opt/claude")),
            "an explicit path wins over any lookup"
        );
        assert_eq!(agent_cli_env("aoe-agent", &[]).unwrap(), None);
    }

    /// Without `libc`, `npm ci` installs the glibc and musl agent builds side by side.
    #[test]
    fn musl_lock_entries_keep_their_libc() {
        for adapter in BUNDLED_ADAPTERS {
            let lock: serde_json::Value = serde_json::from_slice(adapter.package_lock).unwrap();
            let packages = lock["packages"].as_object().unwrap();
            for (key, entry) in packages {
                let Some(glibc_key) = key.strip_suffix("-musl") else {
                    continue;
                };
                assert_eq!(entry["libc"], serde_json::json!(["musl"]), "{key}");
                if let Some(glibc) = packages.get(glibc_key) {
                    assert_eq!(glibc["libc"], serde_json::json!(["glibc"]), "{glibc_key}");
                }
            }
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
}
