//! Smoke test for `aoe update --check`.
//!
//! These spawn a small axum fixture server that serves canned GitHub
//! releases JSON, then run the `aoe` binary as a subprocess pointed at
//! the fixture via `AOE_UPDATE_API_BASE`. Hermetic — never touches the
//! real GitHub API, so they pass on rate-limited CI runners.
//!
//! The fixture lives on its own thread with a dedicated tokio runtime
//! so the outer `#[test]` (sync) can drive it without async plumbing.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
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
    /// Requests the fixture has served on the release-list endpoint.
    list_hits: Arc<AtomicUsize>,
    _shutdown: mpsc::Sender<()>,
}

fn spawn_fixture(latest_version: &str) -> FixtureServer {
    let release = serde_json::json!({
        "tag_name": format!("v{latest_version}"),
        "body": "fixture release notes",
        "published_at": "2026-04-29T00:00:00Z",
    });
    spawn_fixture_with(release.clone(), serde_json::json!([release]))
}

/// Serves `latest` for `releases/latest` and `releases` for the list endpoint.
fn spawn_fixture_with(latest: serde_json::Value, releases: serde_json::Value) -> FixtureServer {
    let (port_tx, port_rx) = mpsc::channel::<u16>();
    let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
    let latest = latest.to_string();
    let releases_value = releases.clone();
    let releases = releases.to_string();
    let list_hits = Arc::new(AtomicUsize::new(0));
    let route_hits = list_hits.clone();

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
                        route_hits.fetch_add(1, Ordering::SeqCst);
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
        list_hits,
        _shutdown: shutdown_tx,
    }
}

/// `--check` prints the current and latest versions and whether an update is
/// available, for a newer release and for the running version.
#[test]
#[serial_test::parallel]
fn update_check_reports_availability_and_exits_zero() {
    for (latest, available) in [("999.0.0", true), (env!("CARGO_PKG_VERSION"), false)] {
        let fixture = spawn_fixture(latest);
        let tmp = tempfile::TempDir::new().unwrap();

        let output = Command::new(aoe_binary())
            .args(["update", "--check"])
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path())
            .env("AOE_UPDATE_API_BASE", &fixture.base_url)
            .output()
            .expect("running aoe update --check");

        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("current:"), "stdout was: {stdout}");
        assert!(
            stdout.contains(&format!("latest:  {latest}")),
            "stdout was: {stdout}"
        );
        assert!(
            stdout.contains(&format!("available: {available}")),
            "stdout was: {stdout}"
        );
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

/// A stable tarball install's `--check` hints at a newer nightly on stderr and leaves stdout
/// alone; other install methods get no hint, since `--channel` would refuse them.
#[test]
#[serial_test::parallel]
fn update_check_hints_newer_nightly_on_stderr_only() {
    let fixture = stable_and_nightly_fixture();
    let (home, installed) = tarball_install();
    let output = Command::new(&installed)
        .args(["update", "--check"])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("AOE_UPDATE_API_BASE", &fixture.base_url)
        .output()
        .expect("running aoe update");

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stdout.contains("available: false"), "stdout was: {stdout}");
    assert!(!stdout.contains("nightly"), "stdout was: {stdout}");
    assert!(
        stderr.contains("v999.0.0-nightly.29990102") && stderr.contains("--channel nightly"),
        "stderr was: {stderr}"
    );
    assert_eq!(
        fixture.list_hits.load(Ordering::SeqCst),
        1,
        "the nightly hint must reuse the update check's release list"
    );

    let other = run_update(&fixture, &["--check"]);
    assert!(other.status.success());
    let stderr = String::from_utf8(other.stderr).unwrap();
    assert!(!stderr.contains("nightly"), "stderr was: {stderr}");
}

/// A list holding only nightlies sends a stable build to `releases/latest`; the nightly hint
/// survives that fallback.
#[test]
#[serial_test::parallel]
fn update_check_hints_nightly_when_the_list_has_no_stable_release() {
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
    let fixture = spawn_fixture_with(
        release(&format!("v{stable}"), &format!("v{stable}"), false),
        serde_json::json!([release(
            "nightly-29990102",
            "Agent of Empires v999.0.0-nightly.29990102",
            true
        )]),
    );
    let (home, installed) = tarball_install();
    let output = Command::new(&installed)
        .args(["update", "--check"])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("AOE_UPDATE_API_BASE", &fixture.base_url)
        .output()
        .expect("running aoe update");

    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("v999.0.0-nightly.29990102"),
        "stderr was: {stderr}"
    );
}

/// `--channel` and `--version` resolve the target from the release list.
#[test]
#[serial_test::parallel]
fn update_check_resolves_explicit_targets() {
    let fixture = stable_and_nightly_fixture();
    let stable = env!("CARGO_PKG_VERSION");
    for (args, latest, available) in [
        (
            vec!["--check", "--channel", "nightly"],
            "999.0.0-nightly.29990102",
            true,
        ),
        (
            vec!["--check", "--version", "nightly-29990101"],
            "999.0.0-nightly.29990101",
            true,
        ),
        (
            vec!["--check", "--version", &format!("v{stable}")],
            stable,
            false,
        ),
        (vec!["--check", "--version", stable], stable, false),
        (
            vec!["--check", "--version", "999.0.0-nightly.29990101"],
            "999.0.0-nightly.29990101",
            true,
        ),
        (vec!["--check", "--channel", "stable"], stable, false),
    ] {
        let output = run_update(&fixture, &args);
        assert!(output.status.success(), "{args:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains(&format!("latest:  {latest}"))
                && stdout.contains(&format!("available: {available}")),
            "{args:?}: {stdout}"
        );
    }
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

/// A nightly whose title names another date is skipped by channel resolution, so the
/// newest consistent nightly is chosen.
#[test]
#[serial_test::parallel]
fn update_channel_nightly_skips_a_release_whose_title_names_another_date() {
    let release = |tag: &str, name: &str| {
        serde_json::json!({
            "tag_name": tag,
            "name": name,
            "body": "",
            "published_at": "2026-04-29T00:00:00Z",
            "prerelease": true,
        })
    };
    let good = release(
        "nightly-29990101",
        "Agent of Empires v999.0.0-nightly.29990101",
    );
    let bad = release(
        "nightly-29990103",
        "Agent of Empires v999.0.0-nightly.29990104",
    );
    let fixture = spawn_fixture_with(good.clone(), serde_json::json!([bad, good]));
    let output = run_update(&fixture, &["--check", "--channel", "nightly"]);

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("latest:  999.0.0-nightly.29990101"),
        "stdout was: {stdout}"
    );
}

/// A failed lookup that is not a 404 must not claim the release does not exist.
#[test]
#[serial_test::parallel]
fn update_explicit_tag_lookup_failure_is_not_reported_as_missing() {
    let fixture = spawn_failing_tag_fixture();
    let output = run_update(&fixture, &["--check", "--version", "nightly-29990101"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("no release found"), "stderr was: {stderr}");
    assert!(stderr.contains("looking up"), "stderr was: {stderr}");
}

/// Answers every release-by-tag request with a 500.
fn spawn_failing_tag_fixture() -> FixtureServer {
    let (port_tx, port_rx) = mpsc::channel::<u16>();
    let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fixture runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind fixture port");
            port_tx
                .send(listener.local_addr().expect("local_addr").port())
                .expect("port channel");
            let app = axum::Router::new().route(
                "/repos/agent-of-empires/agent-of-empires/releases/tags/{tag}",
                axum::routing::get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            );
            tokio::select! {
                _ = axum::serve(listener, app) => {}
                _ = tokio::task::spawn_blocking(move || {
                    let _ = shutdown_rx.recv();
                }) => {}
            }
        });
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{}", port_rx.recv().expect("fixture port")),
        list_hits: Arc::new(AtomicUsize::new(0)),
        _shutdown: shutdown_tx,
    }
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

/// With update checks off, `aoe update --check` makes no nightly lookup and prints no hint,
/// even on a tarball install.
#[test]
#[serial_test::parallel]
fn update_check_hint_respects_disabled_update_checks() {
    let fixture = stable_and_nightly_fixture();
    let (home, installed) = tarball_install();
    let config_dir = home
        .path()
        .join(".config")
        .join(agent_of_empires::session::APP_DIR_NAME_XDG);
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[updates]\nupdate_check_mode = \"off\"\n",
    )
    .unwrap();
    let output = Command::new(&installed)
        .args(["update", "--check"])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("AOE_UPDATE_API_BASE", &fixture.base_url)
        .output()
        .expect("running aoe update");

    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("nightly"), "stderr was: {stderr}");
    assert_eq!(fixture.list_hits.load(Ordering::SeqCst), 0);
}

/// Serves `bytes` at `route` on a fixture thread; returns the base URL.
fn spawn_tarball_server(route: String, bytes: Vec<u8>) -> String {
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
            let app = axum::Router::new().route(
                &route,
                axum::routing::get(move || {
                    let body = bytes.clone();
                    async move { axum::body::Bytes::from(body) }
                }),
            );
            let _ = axum::serve(listener, app).await;
        });
    });
    format!("http://127.0.0.1:{}", port_rx.recv().expect("tarball port"))
}

/// A stable tarball install switches to the newest nightly: the migration warning prints and
/// the binary on disk is replaced. `-y` stands in for the `Proceed?` answer because the prompt
/// needs a TTY.
#[test]
#[serial_test::parallel]
fn update_channel_nightly_replaces_a_tarball_install() {
    use std::os::unix::fs::PermissionsExt;

    const NIGHTLY: &str = "999.0.0-nightly.29990102";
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
    let download_base = spawn_tarball_server(
        format!("/nightly-29990102/aoe-{platform}.tar.gz"),
        std::fs::read(&tarball).unwrap(),
    );

    let (home, installed) = tarball_install();

    let fixture = stable_and_nightly_fixture();
    let output = Command::new(&installed)
        .args(["update", "--channel", "nightly", "-y"])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("AOE_UPDATE_API_BASE", &fixture.base_url)
        .env("AOE_UPDATE_BASE_URL", &download_base)
        .output()
        .expect("running aoe update");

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
