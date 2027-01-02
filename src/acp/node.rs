//! Node.js runtime resolution for acp-worker subprocesses.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// The Node major floor for every adapter.
pub const MIN_NODE_MAJOR: u32 = 22;
/// Minor floor, within `MIN_NODE_MAJOR`, for adapters that ship sources:
/// `--experimental-strip-types`, which runs in-tree adapter sources, arrived
/// in 22.6.
pub const MIN_NODE_MINOR: u32 = 6;

/// The pinned Node version aoe downloads when no host Node is found.
pub const PINNED_NODE_VERSION: &str = "22.21.0";

#[derive(Debug, Error)]
pub enum NodeError {
    #[error("no Node.js >= {0} found and AOE_ACP_NODE is unset")]
    NoNode(u32),
    #[error("Node at {path} is too old (version {found}; need >= {min})")]
    TooOld {
        path: PathBuf,
        found: String,
        min: u32,
    },
    #[error("downloading Node did not finish within {}s", .0.as_secs())]
    FetchTimedOut(Duration),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Result of a successful resolve.
#[derive(Debug, Clone)]
pub struct ResolvedNode {
    pub path: PathBuf,
    pub version: String,
    pub source: NodeSource,
}

#[derive(Debug, Clone, Copy)]
pub enum NodeSource {
    Env,
    Settings,
    Path,
    Bundled,
}

/// Resolve Node.js for structured view use.
pub fn resolve(settings_node_path: &str, app_dir: &Path) -> Result<ResolvedNode, NodeError> {
    resolve_for(settings_node_path, app_dir, false)
}

/// Like [`resolve`]; with `sources` the PATH copy is passed over for the
/// bundled runtime when it cannot run an in-tree adapter's TypeScript.
pub fn resolve_for(
    settings_node_path: &str,
    app_dir: &Path,
    sources: bool,
) -> Result<ResolvedNode, NodeError> {
    if let Ok(env_path) = std::env::var("AOE_ACP_NODE") {
        if !env_path.is_empty() {
            let path = PathBuf::from(env_path);
            return verify_path(&path, NodeSource::Env);
        }
    }

    if !settings_node_path.is_empty() {
        let path = PathBuf::from(settings_node_path);
        return verify_path(&path, NodeSource::Settings);
    }

    if let Some(path) = which("node") {
        match verify_path(&path, NodeSource::Path) {
            Ok(node) if !sources || supports_strip_types(&node.version) => return Ok(node),
            Ok(_) => {}
            Err(error) => {
                debug!(target: "acp.node", %error, path = %path.display(), "passing over the Node on PATH")
            }
        }
    }

    let bundled = bundled_node_path(app_dir);
    if bundled.exists() {
        return verify_path(&bundled, NodeSource::Bundled);
    }

    Err(NodeError::NoNode(MIN_NODE_MAJOR))
}

/// How long `node --version` may run before the probe is killed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

fn probe_version(
    path: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<std::process::Output> {
    let mut cmd = Command::new(path);
    cmd.arg("--version").stdin(Stdio::null());
    crate::process::run_until_cancelled_process_group(&mut cmd, timeout, cancel)
        .and_then(|output| {
            output.ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "node --version timed out")
            })
        })
        .map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("could not run Node at {}: {error}", path.display()),
            )
        })
}

fn verify_path(path: &Path, source: NodeSource) -> Result<ResolvedNode, NodeError> {
    verify_path_within(path, source, PROBE_TIMEOUT, &CancellationToken::new())
}

fn verify_path_within(
    path: &Path,
    source: NodeSource,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ResolvedNode, NodeError> {
    let output = probe_version(path, timeout, cancel)?;
    if !output.status.success() {
        return Err(NodeError::TooOld {
            path: path.to_path_buf(),
            found: "<no version output>".into(),
            min: MIN_NODE_MAJOR,
        });
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if meets_minimum(&raw) != Some(true) {
        return Err(NodeError::TooOld {
            path: path.to_path_buf(),
            found: raw,
            min: MIN_NODE_MAJOR,
        });
    }
    debug!(target: "acp.node", source = ?source, path = %path.display(), version = %raw, "node resolved");
    Ok(ResolvedNode {
        path: path.to_path_buf(),
        version: raw,
        source,
    })
}

fn parse_major_minor(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim().trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|m| m.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor))
}

/// Whether a raw `node --version` string satisfies [`MIN_NODE_MAJOR`].
pub fn meets_minimum(raw: &str) -> Option<bool> {
    parse_major_minor(raw).map(|(major, _)| major >= MIN_NODE_MAJOR)
}

/// Whether `raw` can run an in-tree adapter's TypeScript sources
/// (`MIN_NODE_MAJOR.MIN_NODE_MINOR` or newer).
pub fn supports_strip_types(raw: &str) -> bool {
    parse_major_minor(raw).is_some_and(|(major, minor)| {
        major > MIN_NODE_MAJOR || (major == MIN_NODE_MAJOR && minor >= MIN_NODE_MINOR)
    })
}

fn which(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn bundled_node_path(app_dir: &Path) -> PathBuf {
    app_dir
        .join("acp")
        .join(format!("node-v{PINNED_NODE_VERSION}"))
        .join("bin")
        .join("node")
}

/// Pinned platform-specific tarball SHA-256 values for
/// `PINNED_NODE_VERSION`.
struct PlatformTarball {
    /// e.g., "linux-x64".
    slug: &'static str,
    /// Hex-encoded SHA-256 of the tarball.
    sha256: &'static str,
}

const PINNED_TARBALLS: &[(NodePlatform, PlatformTarball)] = &[
    (
        NodePlatform::LinuxX64,
        PlatformTarball {
            slug: "linux-x64",
            sha256: "71a04f4b9144870c9407b8019fe912514229e50246bc706862eded3ac8e9025d",
        },
    ),
    (
        NodePlatform::LinuxArm64,
        PlatformTarball {
            slug: "linux-arm64",
            sha256: "fe3e371f6f72d07a3f75a94a54c97d652ace6bfcc48f82cc0867f0c0722b84bd",
        },
    ),
    (
        NodePlatform::DarwinX64,
        PlatformTarball {
            slug: "darwin-x64",
            sha256: "8c61b1ab7b3a398717b3503fbd205d239079cac22402ee9327f4d3a240622d86",
        },
    ),
    (
        NodePlatform::DarwinArm64,
        PlatformTarball {
            slug: "darwin-arm64",
            sha256: "54b884588727c9833cad6e4b902f922128b8da136ba845e76e878b0d2d08c8f4",
        },
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodePlatform {
    LinuxX64,
    LinuxArm64,
    DarwinX64,
    DarwinArm64,
    /// Windows uses a .zip; we don't support it via auto-download
    /// today (would need a zip extractor).
    WindowsUnsupported,
}

pub fn detect_platform() -> NodePlatform {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    match (os, arch) {
        ("linux", "x86_64") => NodePlatform::LinuxX64,
        ("linux", "aarch64") => NodePlatform::LinuxArm64,
        ("macos", "x86_64") => NodePlatform::DarwinX64,
        ("macos", "aarch64") => NodePlatform::DarwinArm64,
        ("windows", _) => NodePlatform::WindowsUnsupported,
        _ => NodePlatform::WindowsUnsupported,
    }
}

fn pinned_for(platform: NodePlatform) -> Option<&'static PlatformTarball> {
    PINNED_TARBALLS
        .iter()
        .find(|(p, _)| *p == platform)
        .map(|(_, t)| t)
}

/// Download the pinned Node tarball from nodejs.org/dist and extract
/// to the bundled location. `fetch_timeout` bounds only the network fetch;
/// extraction runs on a blocking thread under a process-wide lock, so it is
/// serialized with every other caller even if this future is dropped.
pub async fn download(
    app_dir: &Path,
    fetch_timeout: Option<Duration>,
) -> Result<ResolvedNode, NodeError> {
    let platform = detect_platform();
    let tarball = pinned_for(platform).ok_or_else(|| {
        warn!(
            target: "acp.node",
            "automated Node download not supported on this platform; install Node {} on PATH or set AOE_ACP_NODE",
            MIN_NODE_MAJOR
        );
        NodeError::NoNode(MIN_NODE_MAJOR)
    })?;

    let url = format!(
        "https://nodejs.org/dist/v{version}/node-v{version}-{slug}.tar.xz",
        version = PINNED_NODE_VERSION,
        slug = tarball.slug,
    );
    info!(target: "acp.node", url = %url, "downloading Node runtime");

    let fetch = fetch_tarball(&url);
    let bytes = match fetch_timeout {
        Some(limit) => tokio::time::timeout(limit, fetch)
            .await
            .map_err(|_| NodeError::FetchTimedOut(limit))??,
        None => fetch.await?,
    };

    let app_dir = app_dir.to_path_buf();
    tokio::task::spawn_blocking(move || install_tarball(&app_dir, tarball, &bytes))
        .await
        .map_err(|e| NodeError::Io(std::io::Error::other(e)))?
}

async fn fetch_tarball(url: &str) -> Result<Vec<u8>, NodeError> {
    let body = reqwest::Client::new()
        .get(url)
        .send()
        .await
        .map_err(|e| NodeError::Io(std::io::Error::other(format!("fetch: {e}"))))?
        .error_for_status()
        .map_err(|e| NodeError::Io(std::io::Error::other(format!("status: {e}"))))?
        .bytes()
        .await
        .map_err(|e| NodeError::Io(std::io::Error::other(format!("body: {e}"))))?;
    Ok(body.into())
}

fn install_tarball(
    app_dir: &Path,
    tarball: &PlatformTarball,
    bytes: &[u8],
) -> Result<ResolvedNode, NodeError> {
    // Adapter installs, plugin installs and a cancelled request's unpack all publish here.
    static PUBLISHING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _publishing = PUBLISHING.lock().unwrap_or_else(|p| p.into_inner());
    let bundled = bundled_node_path(app_dir);
    // A download that waited here reuses the one published ahead of it.
    if let Ok(node) = verify_path(&bundled, NodeSource::Bundled) {
        return Ok(node);
    }
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(tarball.sha256) {
        return Err(NodeError::Io(std::io::Error::other(format!(
            "Node tarball SHA-256 mismatch: expected {} got {}",
            tarball.sha256, actual
        ))));
    }
    info!(target: "acp.node", "downloaded {} bytes; SHA-256 verified", bytes.len());

    let acp_dir = app_dir.join("acp");
    std::fs::create_dir_all(&acp_dir)?;

    let xz_decoder = xz2::read::XzDecoder::new(bytes);
    let mut archive = tar::Archive::new(xz_decoder);
    archive.unpack(&acp_dir)?;

    let extracted = acp_dir.join(format!("node-v{}-{}", PINNED_NODE_VERSION, tarball.slug));
    let stable = acp_dir.join(format!("node-v{}", PINNED_NODE_VERSION));
    if stable.exists() {
        std::fs::remove_dir_all(&stable)?;
    }
    std::fs::rename(&extracted, &stable)?;

    verify_path(&bundled, NodeSource::Bundled)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    struct KillDescendant(std::path::PathBuf);
    impl Drop for KillDescendant {
        fn drop(&mut self) {
            let pid = std::fs::read_to_string(&self.0)
                .ok()
                .and_then(|s| s.trim().parse::<libc::pid_t>().ok());
            if let Some(pid) = pid {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn an_interrupted_probe_kills_its_descendants() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let node = temp.path().join("node");
        let pid_file = temp.path().join("descendant.pid");
        std::fs::write(
            &node,
            "#!/bin/sh\nsleep 30 &\necho $! > \"${0%/*}/descendant.pid\"\nwait\n",
        )
        .unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _cleanup = KillDescendant(pid_file.clone());

        // Cancel once the script has published the descendant, so the group is
        // never killed before the pid exists.
        let cancel = CancellationToken::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while std::time::Instant::now() < deadline
                    && !std::fs::read_to_string(&pid_file)
                        .is_ok_and(|s| s.trim().parse::<u32>().is_ok())
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                cancel.cancel();
            });
            verify_path_within(&node, NodeSource::Env, Duration::from_secs(30), &cancel)
                .expect_err("a cancelled probe must fail");
        });

        let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .expect("the script records the descendant before the probe is cancelled")
            .trim()
            .parse()
            .unwrap();
        // `kill(pid, 0)` also succeeds for a zombie that a non-reaping PID 1 never collects.
        let is_running = |pid: libc::pid_t| {
            let output = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .expect("ps should inspect descendant state");
            let state = String::from_utf8_lossy(&output.stdout);
            output.status.success()
                && !state.trim().is_empty()
                && !state.trim_start().starts_with('Z')
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while is_running(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "descendant {pid} outlived the probe"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_node_that_cannot_run_is_named_in_the_error() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-node");

        let error = verify_path(&missing, NodeSource::Settings).unwrap_err();

        assert!(
            error.to_string().contains(&missing.display().to_string()),
            "{error}"
        );
        assert!(
            matches!(&error, NodeError::Io(source) if source.kind() == std::io::ErrorKind::NotFound)
        );
    }

    #[cfg(unix)]
    fn fake_node(path: &Path, version: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\necho {version}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn resolve_for_falls_back_to_bundled_node() {
        let temp = tempfile::tempdir().unwrap();
        let app_dir = temp.path().join("app");
        let path_dir = temp.path().join("path");
        let current = format!("v{PINNED_NODE_VERSION}");
        let no_strip = format!("v{MIN_NODE_MAJOR}.{}.0", MIN_NODE_MINOR - 1);
        std::fs::create_dir_all(&path_dir).unwrap();
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_NODE"])
            .and_set("PATH", &path_dir);

        // Nothing on PATH and nothing bundled.
        assert!(matches!(
            resolve_for("", &app_dir, false),
            Err(NodeError::NoNode(_))
        ));

        fake_node(&bundled_node_path(&app_dir), &current);
        let resolved = resolve_for("", &app_dir, false).unwrap();
        assert!(matches!(resolved.source, NodeSource::Bundled));

        // A PATH node below the major floor is passed over.
        fake_node(
            &path_dir.join("node"),
            &format!("v{}.0.0", MIN_NODE_MAJOR - 1),
        );
        let resolved = resolve_for("", &app_dir, false).unwrap();
        assert!(matches!(resolved.source, NodeSource::Bundled));

        // A PATH node that runs but cannot strip types is kept unless the
        // adapter ships sources.
        fake_node(&path_dir.join("node"), &no_strip);
        let resolved = resolve_for("", &app_dir, false).unwrap();
        assert!(matches!(resolved.source, NodeSource::Path));
        let resolved = resolve_for("", &app_dir, true).unwrap();
        assert!(matches!(resolved.source, NodeSource::Bundled));
        assert_eq!(resolved.version, current);

        std::fs::remove_file(bundled_node_path(&app_dir)).unwrap();
        assert!(matches!(
            resolve_for("", &app_dir, true),
            Err(NodeError::NoNode(_))
        ));
    }

    #[tokio::test]
    #[ignore = "requires npm and network; run cargo test agent_contract_pinned_node_hashes_match_upstream -- --ignored"]
    async fn agent_contract_pinned_node_hashes_match_upstream() {
        let expected = [
            (NodePlatform::LinuxX64, "linux-x64"),
            (NodePlatform::LinuxArm64, "linux-arm64"),
            (NodePlatform::DarwinX64, "darwin-x64"),
            (NodePlatform::DarwinArm64, "darwin-arm64"),
        ];
        assert_eq!(
            PINNED_TARBALLS.len(),
            expected.len(),
            "expected one Node download row per supported platform"
        );
        for (platform, slug) in expected {
            assert!(
                PINNED_TARBALLS
                    .iter()
                    .any(|(key, tarball)| *key == platform && tarball.slug == slug),
                "missing Node download row for {platform:?} ({slug})"
            );
        }

        let checksums = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap()
            .get(format!(
                "https://nodejs.org/dist/v{PINNED_NODE_VERSION}/SHASUMS256.txt"
            ))
            .send()
            .await
            .expect("fetch Node release checksums")
            .error_for_status()
            .expect("Node checksums HTTP status")
            .text()
            .await
            .expect("read Node release checksums");
        for (_, tarball) in PINNED_TARBALLS {
            let filename = format!("node-v{PINNED_NODE_VERSION}-{}.tar.xz", tarball.slug);
            let upstream = checksums.lines().find_map(|line| {
                let mut fields = line.split_whitespace();
                let hash = fields.next()?;
                (fields.next()? == filename).then_some(hash)
            });
            assert_eq!(upstream, Some(tarball.sha256), "{filename}");
        }
    }
}
