//! A daemon that starts after a plugin publication was cut short recovers it before it is ready.

use std::path::Path;

use aoe_plugin_api::PluginManifest;
use serial_test::serial;

use super::{start_server, ServerConfig};
use crate::plugin::install::publication_crash::{publish_until_killed, MARKER, PUBLICATION_ID};
use crate::plugin::install::{begin_operation, check_recovery_evidence, recover_stale_publication};
use crate::plugin::lockfile::{LockedPlugin, Lockfile};
use crate::session::{Config, PluginConfig};

fn metadata() -> (Option<PluginConfig>, Option<LockedPlugin>) {
    let config = Config::load().unwrap().plugins.remove(PUBLICATION_ID);
    let locked = Lockfile::load().unwrap().get(PUBLICATION_ID).cloned();
    (config, locked)
}

#[tokio::test]
#[ignore = "subprocess fixture for publication crash recovery"]
async fn publication_crash_child() {
    publish_until_killed().await;
}

#[tokio::test]
#[ignore = "subprocess fixture for writable daemon startup"]
async fn publication_restart_child() {
    let Some(home) = std::env::var_os("AOE_PUBLICATION_CRASH_HOME") else {
        return;
    };
    let _home = crate::session::test_support::isolate_app_dir_at(Path::new(&home));
    let transaction = crate::daemon::lifecycle::Transaction::try_acquire().unwrap();
    let _lifetime = transaction.lifetime().unwrap();
    start_server(
        ServerConfig {
            profile: "",
            host: "127.0.0.1",
            port: 0,
            core_only: true,
            read_acquisition: false,
            auth_mode: crate::daemon::serve_launch::AuthMode::None,
            host_token: None,
            read_only: false,
            remote: false,
            tunnel_name: None,
            tunnel_url: None,
            no_tailscale: true,
            funnel_port: 443,
            tailnet: false,
            is_daemon: true,
            passphrase: None,
            behind_proxy: false,
            allow_plaintext_remote: false,
            open_browser: false,
            extra_allowed_hosts: Vec::new(),
            extra_allowed_origins: Vec::new(),
            cityhall_plugins: Vec::new(),
        },
        transaction,
        crate::daemon::lifecycle::StartupProgress::begin(),
        super::watch_termination_signals(),
    )
    .await
    .unwrap();
}

#[tokio::test]
#[serial]
async fn default_remote_publication_reconciles_after_crash() {
    use crate::git::test_support::run_git;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{UnixDatagram, UnixListener, UnixStream};
    use tokio::process::Command;

    let fixture = tempfile::tempdir_in("/tmp").unwrap();
    let repo = fixture.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(
        repo.join("aoe-plugin.toml"),
        "id = \"acme.journal\"\nname = \"Journal\"\nversion = \"2.0.0\"\napi_version = 2\n",
    )
    .unwrap();
    std::fs::write(repo.join("payload"), b"new").unwrap();
    run_git(&repo, &["init", "-q"]);
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-qm", "fixture"]);

    for (case, phase) in [
        ("install-ready", "install-ready"),
        ("install-committed", "install-committed"),
        ("update-displaced", "update-displaced"),
        ("update-committed", "update-committed"),
        ("update-partial", "update-partial"),
        ("replaced-tree", "install-ready"),
        ("changed-birth", "install-ready"),
    ] {
        let home = fixture.path().join(case);
        let _home = crate::session::test_support::isolate_app_dir_at(&home);
        let app = crate::session::get_app_dir().unwrap();
        let plugins = app.join("plugins");
        let installed = plugins.join(PUBLICATION_ID);
        let backup = plugins.join(format!("{PUBLICATION_ID}.bak"));
        let marker = app.join(MARKER);
        let socket = home.join("control");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut daemon = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "server::publication_recovery_tests::publication_crash_child",
                "--ignored",
                "--nocapture",
            ])
            .env("AOE_PUBLICATION_CRASH_HOME", &home)
            .env("AOE_PUBLICATION_CRASH_PHASE", phase)
            .env("AOE_PUBLICATION_CRASH_REPO", &repo)
            .env("AOE_PUBLICATION_CRASH_CONTROL", &socket)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TEMPLATE_DIR", "")
            .env_remove("GIT_CONFIG")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_ALLOW_PROTOCOL")
            .env_remove("GIT_PROTOCOL_FROM_USER")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut control, _) = tokio::select! {
            accepted = listener.accept() => {
                accepted.unwrap_or_else(|error| panic!("{case}: {error}"))
            }
            status = daemon.wait() => panic!("{case} exited before gate: {status:?}"),
        };
        let mut ready = [0];
        control.read_exact(&mut ready).await.unwrap();
        assert_eq!(ready, *b"R");
        let mut evidence = std::fs::read(&marker).unwrap();
        assert!(recover_stale_publication().is_err(), "{case}: live owner");
        assert!(check_recovery_evidence().is_err(), "{case}: worker launch");
        if phase == "update-displaced" {
            assert!(!installed.exists());
        } else {
            assert_eq!(std::fs::read(installed.join("payload")).unwrap(), b"new");
        }
        if phase.starts_with("update") {
            assert_eq!(std::fs::read(backup.join("payload")).unwrap(), b"old");
        }
        daemon.kill().await.unwrap();
        assert!(!daemon.wait().await.unwrap().success());

        if case == "replaced-tree" {
            std::fs::rename(&installed, installed.with_file_name("held")).unwrap();
            std::fs::create_dir(&installed).unwrap();
            std::fs::write(installed.join("payload"), b"foreign").unwrap();
        } else if case == "changed-birth" {
            let mut record: serde_json::Value = serde_json::from_slice(&evidence).unwrap();
            record["new_tree"]["birth"] =
                serde_json::json!({"secs_since_epoch": 1, "nanos_since_epoch": 0});
            evidence = serde_json::to_vec(&record).unwrap();
            evidence.push(b'\n');
            std::fs::write(&marker, &evidence).unwrap();
        }
        if matches!(case, "update-partial" | "replaced-tree" | "changed-birth") {
            assert!(
                recover_stale_publication().is_err(),
                "{case}: ambiguous state must stay fenced"
            );
            assert_eq!(std::fs::read(&marker).unwrap(), evidence);
            assert!(begin_operation().is_err());
            assert!(check_recovery_evidence().is_err());
            if case == "update-partial" {
                assert_eq!(std::fs::read(backup.join("payload")).unwrap(), b"old");
                assert_eq!(std::fs::read(installed.join("payload")).unwrap(), b"new");
                let (config, locked) = metadata();
                assert_eq!(
                    config.unwrap().source.as_deref(),
                    Some("gh:acme/journal@new")
                );
                assert_eq!(locked.unwrap().manifest_hash, "old");
            } else if case == "replaced-tree" {
                assert_eq!(
                    std::fs::read(installed.join("payload")).unwrap(),
                    b"foreign"
                );
            } else {
                assert_eq!(std::fs::read(installed.join("payload")).unwrap(), b"new");
            }
            continue;
        }

        let notify_path = home.join("notify");
        let notify = UnixDatagram::bind(&notify_path).unwrap();
        let mut restarted = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "server::publication_recovery_tests::publication_restart_child",
                "--ignored",
                "--nocapture",
            ])
            .env("AOE_PUBLICATION_CRASH_HOME", &home)
            .env("AOE_TMUX_SOCKET", home.join("tmux.sock"))
            .env("NOTIFY_SOCKET", &notify_path)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut message = [0; 256];
        loop {
            tokio::select! {
                received = notify.recv(&mut message) => match received {
                    Ok(len) if message[..len].starts_with(b"READY=1\n") => break,
                    Ok(_) => {}
                    Err(error) => panic!("{case}: receiving daemon readiness: {error}"),
                },
                status = restarted.wait() => {
                    panic!("{case}: restarted daemon exited before readiness: {status:?}")
                }
            }
        }
        // Check durable state before any plugin operation can recover it.
        assert!(!marker.exists());
        assert!(!backup.exists());
        assert!(std::fs::read_dir(&plugins).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".publish-")
        }));
        let (config, locked) = metadata();
        match case {
            "install-ready" => {
                assert!(!installed.exists());
                assert!(config.is_none() && locked.is_none());
            }
            "update-displaced" => {
                assert_eq!(std::fs::read(installed.join("payload")).unwrap(), b"old");
                assert!(config.unwrap().grant.is_some());
                assert_eq!(locked.unwrap().manifest_hash, "old");
            }
            _ => {
                assert_eq!(std::fs::read(installed.join("payload")).unwrap(), b"new");
                let config = config.unwrap();
                let locked = locked.unwrap();
                assert_eq!(locked.version, "2.0.0");
                assert_eq!(
                    locked.manifest_hash,
                    PluginManifest::hash_bytes(
                        &std::fs::read(installed.join("aoe-plugin.toml")).unwrap()
                    )
                );
                assert_eq!(config.grant.is_some(), case == "install-committed");
            }
        }
        // Serving starts after the handoff, so READY alone cannot satisfy this check.
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut socket =
                UnixStream::connect(crate::daemon::host_transport::local_socket_path().unwrap())
                    .await?;
            socket
                .write_all(
                    b"GET /api/system/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .await?;
            let mut status = [0; 12];
            socket.read_exact(&mut status).await?;
            Ok::<_, std::io::Error>(status)
        })
        .await
        .unwrap_or_else(|error| panic!("{case}: daemon did not serve after readiness: {error}"))
        .unwrap_or_else(|error| panic!("{case}: daemon failed after readiness: {error}"));
        assert_eq!(&status, b"HTTP/1.1 200", "{case}");
        assert!(
            restarted.try_wait().unwrap().is_none(),
            "{case}: the daemon died after readiness"
        );
        restarted.kill().await.unwrap();
        assert!(check_recovery_evidence().is_ok());
        assert!(begin_operation().is_ok());
    }
}
