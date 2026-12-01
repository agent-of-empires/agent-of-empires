//! Migration v002: seed the shared sandbox directories from the legacy named
//! Docker volumes that used to hold agent auth. Files already present in a
//! sandbox dir win, so a dir `sync_agent_config` has populated is safe. The
//! volumes are left in place for the user to remove. A missing, stopped or slow
//! Docker skips the import so it never blocks startup. A probe that does not
//! answer in time skips the import for good: the runner stamps v002 and does
//! not retry on later starts, so the volumes stay for a manual import.

use anyhow::Result;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use tracing::{info, warn};

use crate::process::run_with_timeout;

const DOCKER_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Mapping from legacy named volume to the host-relative sandbox directory.
struct VolumeMigration {
    volume_name: &'static str,
    /// Path relative to home where the sandbox dir lives (e.g. ".claude/sandbox").
    sandbox_rel: &'static str,
}

const VOLUME_MIGRATIONS: &[VolumeMigration] = &[
    VolumeMigration {
        volume_name: "aoe-claude-auth",
        sandbox_rel: ".claude/sandbox",
    },
    VolumeMigration {
        volume_name: "aoe-opencode-auth",
        sandbox_rel: ".local/share/opencode/sandbox",
    },
    VolumeMigration {
        volume_name: "aoe-codex-auth",
        sandbox_rel: ".codex/sandbox",
    },
    VolumeMigration {
        volume_name: "aoe-gemini-auth",
        sandbox_rel: ".gemini/sandbox",
    },
    VolumeMigration {
        volume_name: "aoe-vibe-auth",
        sandbox_rel: ".vibe/sandbox",
    },
];

/// Check whether Docker is available and the daemon is running. A missing
/// binary or a failing `docker info` means there is nothing to import. A probe
/// that does not answer within `timeout` skips the import with a warning. The
/// runner then stamps v002, so the import is not retried on later starts.
fn docker_available(timeout: Duration) -> bool {
    let mut cmd = Command::new("docker");
    cmd.arg("info").stdin(Stdio::null());
    match run_with_timeout(&mut cmd, timeout) {
        Ok(Some(o)) => o.status.success(),
        Ok(None) => {
            warn!(
                target: "migrations",
                "Skipped the legacy volume import: `docker info` did not answer within {timeout:?}"
            );
            false
        }
        Err(_) => false,
    }
}

/// Check whether a named Docker volume exists.
fn volume_exists(name: &str) -> bool {
    Command::new("docker")
        .args(["volume", "inspect", name])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Find a container image available locally to use for volume extraction.
/// Tries the AOE sandbox image first, then small well-known images, then
/// falls back to whatever is locally available.
fn find_local_image() -> Option<String> {
    let candidates = [
        "ghcr.io/njbrake/aoe-sandbox:latest",
        "alpine",
        "busybox",
        "ubuntu",
    ];

    // Check well-known small images first.
    for candidate in candidates {
        let ok = Command::new("docker")
            .args(["image", "inspect", candidate])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return Some(candidate.to_string());
        }
    }

    // Fall back to any locally available image.
    let output = Command::new("docker")
        .args(["images", "-q", "--format", "{{.Repository}}:{{.Tag}}"])
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .next()
        .filter(|s| !s.is_empty() && !s.contains("<none>"))
        .map(|s| s.to_string())
}

/// Extract contents of a named volume into a temp directory using a locally
/// available image. Returns the temp dir path on success. Caller is responsible
/// for cleaning up the temp dir.
fn extract_volume_to_temp(volume_name: &str, image: &str) -> Result<std::path::PathBuf> {
    let tmp = std::env::temp_dir().join(format!("aoe-migration-{}", volume_name));
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp)?;
    }
    std::fs::create_dir_all(&tmp)?;

    let tmp_str = tmp.to_string_lossy();
    let output = Command::new("docker")
        .args([
            "run",
            "--rm",
            "-v",
            &format!("{}:/vol", volume_name),
            "-v",
            &format!("{}:/host", tmp_str),
            image,
            "sh",
            "-c",
            "cp -a /vol/. /host/",
        ])
        .output()?;

    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "Failed to extract volume {}: {}",
            volume_name,
            stderr.trim()
        );
    }

    Ok(tmp)
}

/// Merge files from src into dest, skipping files that already exist in dest.
/// This preserves any files that sync_agent_config has already placed.
fn merge_into(src: &Path, dest: &Path) -> Result<u32> {
    std::fs::create_dir_all(dest)?;
    let mut count = 0;

    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dest.join(entry.file_name());
        let metadata = match std::fs::metadata(entry.path()) {
            Ok(m) => m,
            Err(_) => continue,
        };

        if metadata.is_dir() {
            count += merge_into(&entry.path(), &target)?;
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target)?;
            count += 1;
        }
    }

    Ok(count)
}

pub fn run() -> Result<()> {
    run_with_probe_timeout(DOCKER_PROBE_TIMEOUT)
}

fn run_with_probe_timeout(probe_timeout: Duration) -> Result<()> {
    if !docker_available(probe_timeout) {
        info!("Docker not available, skipping volume migration");
        return Ok(());
    }

    let Some(home) = dirs::home_dir() else {
        info!("Cannot determine home directory, skipping volume migration");
        return Ok(());
    };

    // Find a locally available image to use for extraction. Avoids pulling
    // images (which can fail if Docker's credential helper has keychain issues).
    let image = match find_local_image() {
        Some(img) => {
            info!("Using local image '{}' for volume extraction", img);
            img
        }
        None => {
            // Try pulling alpine as a last resort, with a timeout so we don't hang
            // on slow/absent networks.
            info!("No local images found, attempting to pull alpine (15s timeout)");
            let mut pull = Command::new("docker");
            pull.args(["pull", "alpine"]).stdin(Stdio::null());
            let pull = run_with_timeout(&mut pull, Duration::from_secs(15));
            match pull {
                Ok(Some(out)) if out.status.success() => "alpine".to_string(),
                _ => {
                    tracing::warn!(target: "migrations",
                        "No container images available for volume migration. \
                         Run 'docker pull alpine' manually and restart to retry."
                    );
                    return Ok(());
                }
            }
        }
    };

    for migration in VOLUME_MIGRATIONS {
        if !volume_exists(migration.volume_name) {
            continue;
        }

        let sandbox_dir = home.join(migration.sandbox_rel);

        info!(
            "Merging data from named volume {} into {}",
            migration.volume_name,
            sandbox_dir.display()
        );

        // Extract to a temp dir first, then merge only missing files.
        let tmp = match extract_volume_to_temp(migration.volume_name, &image) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(target: "migrations", "Failed to extract volume {}: {}", migration.volume_name, e);
                continue;
            }
        };

        match merge_into(&tmp, &sandbox_dir) {
            Ok(n) => {
                info!(
                    "Merged {} new file(s) from volume {} into {}",
                    n,
                    migration.volume_name,
                    sandbox_dir.display()
                );
            }
            Err(e) => {
                tracing::warn!(target: "migrations",
                    "Failed to merge files from volume {}: {}",
                    migration.volume_name,
                    e
                );
            }
        }

        // Clean up temp dir.
        if let Err(e) = std::fs::remove_dir_all(&tmp) {
            tracing::debug!(target: "migrations", "Failed to clean up temp dir {}: {}", tmp.display(), e);
        }
    }

    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::session::test_support::EnvGuard;
    use serial_test::serial;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;
    use tempfile::TempDir;

    #[test]
    fn merge_into_copies_recurses_and_keeps_existing() {
        let src = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        std::fs::write(src.path().join("new.txt"), "src new").unwrap();
        std::fs::write(src.path().join("both.txt"), "src both").unwrap();
        std::fs::create_dir_all(src.path().join("a/b")).unwrap();
        std::fs::write(src.path().join("a/b/deep.txt"), "src deep").unwrap();
        std::fs::write(dest.path().join("both.txt"), "dest both").unwrap();

        let count = merge_into(src.path(), dest.path()).unwrap();

        assert_eq!(count, 2);
        let read = |p: &str| std::fs::read_to_string(dest.path().join(p)).unwrap();
        assert_eq!(read("new.txt"), "src new");
        assert_eq!(read("a/b/deep.txt"), "src deep");
        assert_eq!(read("both.txt"), "dest both");
        assert_eq!(merge_into(src.path(), dest.path()).unwrap(), 0);
    }

    /// Puts a fake `docker` running `body` first on PATH.
    fn fake_docker(body: &str) -> (TempDir, EnvGuard) {
        let bin = TempDir::new().unwrap();
        let script = bin.path().join("docker");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin.path().to_path_buf()];
        paths.extend(std::env::split_paths(&old_path));
        let guard = EnvGuard::set(&[("PATH", std::env::join_paths(paths).unwrap())]);
        (bin, guard)
    }

    #[test]
    #[serial]
    fn docker_probe_timeout_skips_the_import_and_a_failing_probe_does_too() {
        let (bin, _guard) = fake_docker(
            "d=$(dirname \"$0\")\ntouch \"$d/started\"\nsleep 20\ntouch \"$d/finished\"",
        );
        let started = bin.path().join("started");
        let finished = bin.path().join("finished");
        let _diag = crate::test_diag::on_panic("docker probe timeout", || {
            format!(
                "started={} finished={}",
                started.exists(),
                finished.exists()
            )
        });

        let start = Instant::now();
        run_with_probe_timeout(Duration::from_secs(2)).unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(10), "run took {elapsed:?}");
        assert!(started.exists(), "the fake docker never ran");
        assert!(!finished.exists(), "run waited for the fake docker");

        let (_bin, _guard) = fake_docker("exit 1");
        run_with_probe_timeout(Duration::from_secs(5)).unwrap();
    }
}
