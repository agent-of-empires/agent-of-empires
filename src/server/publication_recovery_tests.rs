//! A daemon that starts after a plugin publication was cut short recovers it before it is ready.

use std::io;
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

#[test]
#[serial]
fn default_remote_publication_reconciles_after_crash() {
    use crate::git::test_support::run_git;
    use std::io::Read as _;
    use std::os::unix::net::{UnixDatagram, UnixListener};
    use std::time::{Duration, Instant};

    struct Daemon(std::process::Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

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
        listener.set_nonblocking(true).unwrap();
        let mut daemon = Daemon(
            std::process::Command::new(std::env::current_exe().unwrap())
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
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut control = loop {
            match listener.accept() {
                Ok((control, _)) => break control,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        daemon.0.try_wait().unwrap().is_none(),
                        "{case} exited before gate"
                    );
                    assert!(Instant::now() < deadline, "{case} did not reach gate");
                    std::thread::yield_now();
                }
                Err(error) => panic!("{case}: {error}"),
            }
        };
        control.set_nonblocking(false).unwrap();
        control
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut ready = [0];
        control.read_exact(&mut ready).unwrap();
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
        daemon.0.kill().unwrap();
        assert!(!daemon.0.wait().unwrap().success());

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
        notify
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut restarted = Daemon(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "server::publication_recovery_tests::publication_restart_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("AOE_PUBLICATION_CRASH_HOME", &home)
                .env("AOE_TMUX_SOCKET", home.join("tmux.sock"))
                .env("NOTIFY_SOCKET", &notify_path)
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut message = [0; 256];
        loop {
            match notify.recv(&mut message) {
                Ok(len) if message[..len].starts_with(b"READY=1\n") => break,
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => panic!("{case}: receiving daemon readiness: {error}"),
            }
            assert!(
                restarted.0.try_wait().unwrap().is_none(),
                "{case}: restarted daemon exited before readiness"
            );
            assert!(
                Instant::now() < deadline,
                "{case}: daemon startup timed out"
            );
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
        drop(restarted);
        assert!(check_recovery_evidence().is_ok());
        assert!(begin_operation().is_ok());
    }
}
