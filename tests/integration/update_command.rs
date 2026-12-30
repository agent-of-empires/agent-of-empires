//! `aoe update --channel` and `--version` against the real binary.
//!
//! An axum fixture on its own thread serves canned GitHub releases JSON, and
//! `AOE_UPDATE_API_BASE` points the binary at it, so no test touches the network.

use std::process::Command;
use std::sync::mpsc;
use std::thread;

fn aoe_binary() -> &'static str {
    env!("CARGO_BIN_EXE_aoe")
}

/// Start an axum server that returns canned JSON for the two GitHub
/// release endpoints aoe queries. Returns the base URL plus a shutdown
/// channel; dropping the sender doesn't matter (the thread exits when
/// the process does), the channel is here so a future test can stop
/// the server early if needed.
struct FixtureServer {
    base_url: String,
    _shutdown: mpsc::Sender<()>,
}

/// Serves `latest` for `releases/latest` and `releases` for the list endpoint.
fn spawn_fixture_with(latest: serde_json::Value, releases: serde_json::Value) -> FixtureServer {
    let (port_tx, port_rx) = mpsc::channel::<u16>();
    let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
    let latest = latest.to_string();
    let releases_value = releases.clone();
    let releases = releases.to_string();

    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fixture runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind fixture port");
            let port = listener.local_addr().expect("local_addr").port();
            port_tx.send(port).expect("port channel");

            let app = axum::Router::new()
                .route(
                    "/repos/agent-of-empires/agent-of-empires/releases/latest",
                    axum::routing::get(move || {
                        let body = latest.clone();
                        async move {
                            (
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                body,
                            )
                        }
                    }),
                )
                .route(
                    "/repos/agent-of-empires/agent-of-empires/releases/tags/{tag}",
                    axum::routing::get(
                        move |axum::extract::Path(tag): axum::extract::Path<String>| {
                            let found = releases_value
                                .as_array()
                                .and_then(|all| all.iter().find(|r| r["tag_name"] == tag.as_str()))
                                .map(|r| r.to_string());
                            async move {
                                match found {
                                    Some(body) => (
                                        axum::http::StatusCode::OK,
                                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                                        body,
                                    ),
                                    None => (
                                        axum::http::StatusCode::NOT_FOUND,
                                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                                        "{}".to_string(),
                                    ),
                                }
                            }
                        },
                    ),
                )
                .route(
                    "/repos/agent-of-empires/agent-of-empires/releases",
                    axum::routing::get(move || {
                        let body = releases.clone();
                        async move {
                            (
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                body,
                            )
                        }
                    }),
                );

            let serve = axum::serve(listener, app);
            tokio::select! {
                _ = serve => {}
                _ = tokio::task::spawn_blocking(move || {
                    let _ = shutdown_rx.recv();
                }) => {}
            }
        });
    });

    let port = port_rx.recv().expect("port from fixture");
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        _shutdown: shutdown_tx,
    }
}

fn stable_and_nightly_fixture() -> FixtureServer {
    let stable = env!("CARGO_PKG_VERSION");
    let release = |tag: &str, name: &str, prerelease: bool| {
        serde_json::json!({
            "tag_name": tag,
            "name": name,
            "body": "",
            "published_at": "2026-04-29T00:00:00Z",
            "prerelease": prerelease,
        })
    };
    let stable_release = release(&format!("v{stable}"), &format!("v{stable}"), false);
    spawn_fixture_with(
        stable_release.clone(),
        serde_json::json!([
            release(
                "nightly-29990102",
                "Agent of Empires v999.0.0-nightly.29990102",
                true
            ),
            stable_release,
            release(
                "nightly-29990101",
                "Agent of Empires v999.0.0-nightly.29990101",
                true
            ),
        ]),
    )
}

fn run_update(fixture: &FixtureServer, args: &[&str]) -> std::process::Output {
    let tmp = tempfile::TempDir::new().unwrap();
    Command::new(aoe_binary())
        .arg("update")
        .args(args)
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("AOE_UPDATE_API_BASE", &fixture.base_url)
        .output()
        .expect("running aoe update")
}

/// Copies the test binary to `$HOME/.local/bin/aoe` under a fresh HOME, where install
/// detection sees an install-script tarball install.
fn tarball_install() -> (tempfile::TempDir, std::path::PathBuf) {
    let home = tempfile::TempDir::new().unwrap();
    let bin_dir = home.path().join(".local").join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let installed = bin_dir.join("aoe");
    std::fs::copy(aoe_binary(), &installed).unwrap();
    (home, installed)
}

/// A full nightly version must match the release on its date, not just the date.
#[test]
#[serial_test::parallel]
fn update_explicit_nightly_version_with_wrong_prefix_is_rejected() {
    let fixture = stable_and_nightly_fixture();
    let output = run_update(
        &fixture,
        &["--check", "--version", "1.99.9-nightly.29990101"],
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("no release found"), "stderr was: {stderr}");
}

/// An exact nightly tag whose release title names another nightly is rejected, so the
/// download cannot target a different date than the one asked for.
#[test]
#[serial_test::parallel]
fn update_explicit_nightly_tag_with_mismatched_title_is_rejected() {
    let release = serde_json::json!({
        "tag_name": "nightly-29990103",
        "name": "Agent of Empires v999.0.0-nightly.29990104",
        "body": "",
        "published_at": "2026-04-29T00:00:00Z",
        "prerelease": true,
    });
    let fixture = spawn_fixture_with(release.clone(), serde_json::json!([release]));
    let output = run_update(&fixture, &["--check", "--version", "nightly-29990103"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("no release found"), "stderr was: {stderr}");
}

/// An explicit target on an install that is not an install-script tarball is refused before
/// any release lookup, so the refusal holds offline.
#[test]
#[serial_test::parallel]
fn update_explicit_target_refuses_non_tarball_install_without_network() {
    let tmp = tempfile::TempDir::new().unwrap();
    let output = Command::new(aoe_binary())
        .args(["update", "--channel", "nightly", "-y"])
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("AOE_UPDATE_API_BASE", "http://127.0.0.1:1")
        .output()
        .expect("running aoe update");

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("tarball") && stderr.contains("curl -fsSL"),
        "stderr was: {stderr}"
    );
}

/// Serves each `(route, bytes)` on a fixture thread; returns the base URL.
fn spawn_download_server(files: Vec<(String, Vec<u8>)>) -> String {
    let (port_tx, port_rx) = mpsc::channel::<u16>();
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tarball server runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind tarball port");
            port_tx
                .send(listener.local_addr().expect("local_addr").port())
                .expect("port channel");
            let mut app = axum::Router::new();
            for (route, bytes) in files {
                app = app.route(
                    &route,
                    axum::routing::get(move || {
                        let body = bytes.clone();
                        async move { axum::body::Bytes::from(body) }
                    }),
                );
            }
            let _ = axum::serve(listener, app).await;
        });
    });
    format!("http://127.0.0.1:{}", port_rx.recv().expect("tarball port"))
}

const NIGHTLY: &str = "999.0.0-nightly.29990102";

/// The release asset name and bytes of a tarball whose `aoe` only reports [`NIGHTLY`].
fn nightly_tarball() -> (String, Vec<u8>) {
    use std::os::unix::fs::PermissionsExt;

    let platform = agent_of_empires::update::install::current_platform_string().unwrap();
    let build = tempfile::TempDir::new().unwrap();
    let script = build.path().join(format!("aoe-{platform}"));
    std::fs::write(&script, format!("#!/bin/sh\necho 'aoe {NIGHTLY}'\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tarball = build.path().join("aoe.tar.gz");
    let tar = Command::new("tar")
        .arg("czf")
        .arg(&tarball)
        .arg("-C")
        .arg(build.path())
        .arg(format!("aoe-{platform}"))
        .status()
        .unwrap();
    assert!(tar.success(), "tar czf failed");
    (
        format!("aoe-{platform}.tar.gz"),
        std::fs::read(&tarball).unwrap(),
    )
}

/// The `.sha256` file the release workflow writes with `shasum -a 256`.
fn checksum_file(asset: &str, bytes: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{hex}  {asset}\n").into_bytes()
}

/// Updates `installed` to a nightly release with this `.sha256`, or none.
fn update_to_nightly(
    home: &std::path::Path,
    installed: &std::path::Path,
    (asset, tarball): (String, Vec<u8>),
    checksum: Option<Vec<u8>>,
) -> std::process::Output {
    let route = format!("/nightly-29990102/{asset}");
    let mut files = vec![(route.clone(), tarball)];
    files.extend(checksum.map(|body| (format!("{route}.sha256"), body)));
    let download_base = spawn_download_server(files);
    let fixture = stable_and_nightly_fixture();
    Command::new(installed)
        .args(["update", "--channel", "nightly", "-y"])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("AOE_UPDATE_API_BASE", &fixture.base_url)
        .env("AOE_UPDATE_BASE_URL", &download_base)
        .output()
        .expect("running aoe update")
}

/// A stable tarball install switches to the newest nightly: the migration warning prints and
/// the binary on disk is replaced. `-y` stands in for the `Proceed?` answer because the prompt
/// needs a TTY.
#[test]
#[serial_test::parallel]
fn update_channel_nightly_replaces_a_tarball_install() {
    let (asset, tarball) = nightly_tarball();
    let checksum = checksum_file(&asset, &tarball);
    let (home, installed) = tarball_install();
    let output = update_to_nightly(home.path(), &installed, (asset, tarball), Some(checksum));

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("WARNING: moving to a nightly"), "{stdout}");
    assert!(
        stdout.contains(&format!("Updated to v{NIGHTLY}")),
        "{stdout}"
    );

    let version = Command::new(&installed).arg("--version").output().unwrap();
    let version = String::from_utf8_lossy(&version.stdout);
    assert!(version.contains(NIGHTLY), "version output: {version}");
}

#[test]
#[serial_test::parallel]
fn update_refuses_a_tarball_without_a_matching_checksum() {
    let (asset, tarball) = nightly_tarball();
    let (home, installed) = tarball_install();
    let before = std::fs::read(&installed).unwrap();
    for (checksum, message) in [
        (
            Some(checksum_file(&asset, b"other")),
            "does not match its published checksum",
        ),
        (None, "Could not download the checksum"),
    ] {
        let release = (asset.clone(), tarball.clone());
        let output = update_to_nightly(home.path(), &installed, release, checksum);

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{message}: update succeeded");
        assert!(stderr.contains(message), "stderr was: {stderr}");
        assert!(
            std::fs::read(&installed).unwrap() == before,
            "{message}: the installed binary changed"
        );
        let left = std::fs::read_dir(installed.parent().unwrap()).unwrap();
        assert_eq!(left.count(), 1, "{message}: download left behind");
    }
}

/// `scripts/install.sh` with a `curl` that serves release files from a directory.
#[test]
#[serial_test::parallel]
fn install_script_installs_only_a_tarball_with_a_matching_checksum() {
    use std::os::unix::fs::PermissionsExt;

    let (asset, tarball) = nightly_tarball();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/install.sh");
    let system_tar = which::which("tar").unwrap();
    for (checksum, message) in [
        (Some(checksum_file(&asset, &tarball)), None),
        (
            Some(checksum_file(&asset, b"other")),
            Some("does not match its published checksum"),
        ),
        (None, Some("Could not download the checksum")),
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let curl = dir.path().join("curl");
        std::fs::write(&curl, "#!/bin/sh\ncp \"${0%/*}/${2##*/}\" \"$4\"\n").unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tar = dir.path().join("tar");
        std::fs::write(
            &tar,
            "#!/bin/sh\nprintf extracted > \"$TAR_LOG\"\nexec \"$REAL_TAR\" \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&tar, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tar_log = dir.path().join("extracted");
        std::fs::write(dir.path().join(&asset), &tarball).unwrap();
        if let Some(checksum) = checksum {
            std::fs::write(dir.path().join(format!("{asset}.sha256")), checksum).unwrap();
        }
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap()
        );
        let output = Command::new("bash")
            .arg(&script)
            .args(["--version", "nightly-29990102"])
            .env("HOME", dir.path())
            .env("INSTALL_DIR", dir.path().join("bin"))
            .env("REAL_TAR", &system_tar)
            .env("TAR_LOG", &tar_log)
            .env("PATH", path)
            .output()
            .expect("running install.sh");

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), message.is_none(), "{stderr}");
        assert!(stderr.contains(message.unwrap_or_default()), "{stderr}");
        assert_eq!(dir.path().join("bin/aoe").exists(), message.is_none());
        assert_eq!(
            tar_log.exists(),
            message.is_none(),
            "unverified archive was extracted"
        );
    }
}
