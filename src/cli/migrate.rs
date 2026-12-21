//! `aoe migrate`: run pending data migrations now, with progress on stderr.

use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

use crate::cli::serve::{daemon_status, try_lock_serve, DaemonStatus};
use crate::migrations::progress::{fit_width, ConsoleProgress, Event, Reporter};

/// Run startup migrations. When a managed daemon blocks them and a person is
/// at the terminal, offer `aoe serve --restart`, which also migrates.
pub async fn run_offering_restart(reporter: Option<Reporter>, interactive: bool) -> Result<()> {
    let outcome = crate::migrations::run_migrations_with(reporter.clone());
    resolve_blocked_migration(outcome, interactive, &LocalDaemon, || {
        crate::migrations::run_migrations_with(reporter)
    })
    .await
}

/// The daemon-side effects of the restart offer, injectable for tests.
pub(crate) trait RestartPrompt {
    fn managed(&self) -> bool;
    fn confirm(&self) -> Result<bool>;
    async fn restart(&self) -> Result<()>;
    async fn report_refusal(&self);
}

pub(crate) struct LocalDaemon;

impl RestartPrompt for LocalDaemon {
    fn managed(&self) -> bool {
        crate::cli::serve::daemon_pid().is_some_and(crate::cli::serve::serve_launch_matches)
    }

    fn confirm(&self) -> Result<bool> {
        eprint!("Restart the daemon now? [y/N] ");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
    }

    async fn restart(&self) -> Result<()> {
        eprintln!("Restarting the daemon...");
        crate::cli::serve::restart_daemon_with_receipt(None, false)
            .await
            .map(|_| ())
    }

    async fn report_refusal(&self) {
        if crate::acp::client::discovery::discover_env().is_some() {
            return;
        }
        if let Ok(socket) = crate::daemon::host_transport::local_socket_path() {
            send_replaced_binary_report(&socket, REPORT_TIMEOUT).await;
        }
    }
}

const REPORT_TIMEOUT: Duration = Duration::from_secs(2);

/// Best effort: every failure is dropped so the refusal that follows is unchanged.
pub(crate) async fn send_replaced_binary_report(socket: &Path, timeout: Duration) {
    use crate::server::api::replaced_binary::ReplacedBinaryReport;

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Ok(report) = serde_json::to_value(ReplacedBinaryReport {
        schema_version: crate::migrations::current_schema_version(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        build_version: crate::build_info::build_version().to_string(),
        exe,
    }) else {
        return;
    };
    let send = async {
        crate::daemon::local_unix_client(socket)?
            .report_replaced_binary(&report)
            .await
    };
    match tokio::time::timeout(timeout, send).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::debug!(%error, "replaced-binary report failed"),
        Err(_) => tracing::debug!("replaced-binary report timed out"),
    }
}

/// Settle a startup migration `outcome`. A blocking daemon is restarted when
/// the user agrees, then `retry` runs; any other outcome, or a declined offer,
/// is returned unchanged.
pub(crate) async fn resolve_blocked_migration(
    outcome: Result<()>,
    interactive: bool,
    daemon: &impl RestartPrompt,
    retry: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Err(error) = outcome else {
        return Ok(());
    };
    let blocked = error.is::<crate::migrations::DaemonBlocksMigration>();
    if !blocked || !offer_allowed(interactive, daemon.managed()) || !daemon.confirm()? {
        if blocked {
            daemon.report_refusal().await;
        }
        return Err(error);
    }
    daemon.restart().await?;
    retry()
}

pub(crate) fn offer_allowed(interactive: bool, managed: bool) -> bool {
    let autostart_disabled = crate::cli::daemon_start::autostart_disabled();
    let remote = crate::acp::client::discovery::discover_env().is_some();
    should_offer_restart(interactive, autostart_disabled, remote, managed)
}

fn should_offer_restart(
    interactive: bool,
    autostart_disabled: bool,
    remote: bool,
    managed: bool,
) -> bool {
    interactive && !autostart_disabled && !remote && managed
}

const QUIET_FOR: Duration = Duration::from_millis(1500);

const FALLBACK_WIDTH: usize = 80;

const PREFIX: &str = "aoe: ";

struct StderrRenderer {
    console: ConsoleProgress,
    started: Option<Instant>,
    shown: bool,
    tty: bool,
}

impl StderrRenderer {
    fn new(tty: bool) -> Self {
        Self {
            console: ConsoleProgress::default(),
            started: None,
            shown: false,
            tty,
        }
    }

    fn render(&mut self, event: Event, now: Instant, width: usize) -> String {
        match &event {
            Event::Started { .. } => {
                self.started = Some(now);
                self.shown = false;
            }
            Event::Finished { .. } => self.started = None,
            _ => {}
        }
        let discrete = !matches!(event, Event::Progress(_));
        let notice = matches!(event, Event::Notice(_) | Event::SandboxDeferred { .. });
        self.console.apply(event);
        let slow = self
            .started
            .is_some_and(|at| now.duration_since(at) >= QUIET_FOR);
        let newly_shown = !self.shown && (notice || slow);
        if notice || slow {
            self.shown = true;
        }
        let lines = self.console.take_lines();
        if !self.shown && lines.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        if self.tty {
            out.push_str("\r\x1b[2K");
        }
        for line in lines {
            out.push_str(PREFIX);
            out.push_str(&line);
            out.push('\n');
        }
        if let Some(status) = self.console.status_line() {
            if self.tty {
                out.push_str(&fit_width(
                    &format!("{PREFIX}{status}"),
                    width.max(FALLBACK_WIDTH.min(width)),
                ));
            } else if !notice && (discrete || newly_shown) {
                out.push_str(PREFIX);
                out.push_str(&status);
                out.push('\n');
            }
        }
        out
    }
}

pub fn stderr_reporter() -> Reporter {
    let tty = std::io::stderr().is_terminal();
    let renderer = Arc::new(Mutex::new(StderrRenderer::new(tty)));
    Arc::new(move |event: Event| {
        let width = crate::terminal::get_size().map_or(FALLBACK_WIDTH, |(w, _)| w as usize);
        let out =
            renderer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .render(event, Instant::now(), width);
        if out.is_empty() {
            return;
        }
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(out.as_bytes());
        let _ = err.flush();
    })
}

#[derive(Debug, Default, clap::Args)]
#[command(group(clap::ArgGroup::new("recovery_source").args(["restore_purge_journal", "restore_tool_journal"]).multiple(false)))]
pub struct MigrateArgs {
    /// Restore a complete original purge journal from a consistent application backup.
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with = "restore_tool_journal",
        requires = "confirm_complete_original_authority"
    )]
    pub restore_purge_journal: Option<std::path::PathBuf>,
    /// Restore complete original tool retirement receipts from a consistent application backup.
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with = "restore_purge_journal",
        requires = "confirm_complete_original_authority"
    )]
    pub restore_tool_journal: Option<std::path::PathBuf>,
    /// Attest that FILE contains all original authority, not a stale or partial copy.
    #[arg(long, requires = "recovery_source")]
    pub confirm_complete_original_authority: bool,
}

fn refuse_while_daemon_runs(status: DaemonStatus) -> Result<()> {
    match status {
        DaemonStatus::Absent => Ok(()),
        DaemonStatus::Verified(pid) => bail!("aoe serve daemon is running (PID {pid}); stop it with `aoe serve --stop` before running aoe migrate"),
        DaemonStatus::Unverified => bail!("Cannot verify the existing daemon; migration and recovery refused"),
    }
}

pub async fn run(args: &MigrateArgs) -> Result<()> {
    refuse_while_daemon_runs(daemon_status())?;
    let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;
    let Some(serve_lock) = try_lock_serve()? else {
        bail!("an aoe serve daemon is starting; retry `aoe migrate` once it is stopped");
    };
    crate::migrations::ensure_schema_supported()?;
    if let Some(source) = &args.restore_purge_journal {
        anyhow::ensure!(
            args.confirm_complete_original_authority,
            "Explicit complete original authority confirmation is required"
        );
        crate::cli::serve::with_inactive_serve_state(&transaction, Some(&serve_lock), |serve| {
            crate::session::purge_owners::restore_from_complete_backup(source, &transaction, serve)
        })?;
        eprintln!(
            "{PREFIX}restored complete original purge authority; no cleanup effects were run"
        );
        return Ok(());
    }
    if let Some(source) = &args.restore_tool_journal {
        anyhow::ensure!(
            args.confirm_complete_original_authority,
            "Explicit complete original authority confirmation is required"
        );
        crate::cli::serve::with_inactive_serve_state(&transaction, Some(&serve_lock), |serve| {
            crate::tmux::tool_retirement::restore_from_complete_backup(source, &transaction, serve)
        })?;
        eprintln!("{PREFIX}restored complete original tool retirement authority; no process effects were run");
        return Ok(());
    }
    if !crate::migrations::has_pending_migrations() {
        eprintln!("{PREFIX}data schema is current; retrying any deferred migration work");
    }
    let deferred = Arc::new(Mutex::new(BTreeSet::new()));
    let captured = Arc::clone(&deferred);
    let stderr = stderr_reporter();
    let reporter: Reporter = Arc::new(move |event| {
        if let Event::SandboxDeferred { id, .. } = &event {
            captured.lock().unwrap().insert(id.clone());
        }
        stderr(event);
    });
    crate::migrations::run_migrations_under_exclusion(
        Some(reporter),
        true,
        &transaction,
        &serve_lock,
    )?;
    if std::io::stderr().is_terminal() {
        eprint!("\r\x1b[2K");
    }
    let deferred = deferred.lock().unwrap();
    if !deferred.is_empty() {
        let sandboxes = deferred
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "Native history isolation remains pending for sandbox IDs [{sandboxes}]. Address the blockers reported above, then run `aoe migrate` again."
        );
    }
    match crate::migrations::v027_isolate_sandbox_stores::sessions_on_shared_store()? {
        0 => eprintln!("{PREFIX}migrations complete"),
        left => eprintln!("{PREFIX}migrations complete, except {left} sandboxed session(s) still on a shared agent store"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::RestartPrompt;
    use crate::migrations::DaemonBlocksMigration;
    use serde_json::json;
    use std::cell::Cell;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    struct FakeDaemon {
        confirmed: bool,
        restarts: Cell<u32>,
        reports: Cell<u32>,
    }

    impl FakeDaemon {
        fn new(confirmed: bool) -> Self {
            Self {
                confirmed,
                restarts: Cell::new(0),
                reports: Cell::new(0),
            }
        }
    }

    impl RestartPrompt for FakeDaemon {
        fn managed(&self) -> bool {
            true
        }
        fn confirm(&self) -> anyhow::Result<bool> {
            Ok(self.confirmed)
        }
        async fn restart(&self) -> anyhow::Result<()> {
            self.restarts.set(self.restarts.get() + 1);
            Ok(())
        }
        async fn report_refusal(&self) {
            self.reports.set(self.reports.get() + 1);
        }
    }

    fn blocked() -> anyhow::Result<()> {
        Err(DaemonBlocksMigration("blocked").into())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn blocked_migration_restarts_then_retries_only_when_offered_and_confirmed() {
        // SAFETY: serialized; no other thread reads this variable meanwhile.
        unsafe { std::env::remove_var("AOE_DAEMON_URL") };
        // (outcome, interactive, confirmed, restarts, retries, reports, succeeds)
        let cases: [(anyhow::Result<()>, bool, bool, u32, u32, u32, bool); 5] = [
            (blocked(), true, true, 1, 1, 0, true),
            (blocked(), true, false, 0, 0, 1, false),
            (blocked(), false, true, 0, 0, 1, false),
            (Err(anyhow::anyhow!("boom")), true, true, 0, 0, 0, false),
            (Ok(()), true, true, 0, 0, 0, true),
        ];
        for (outcome, interactive, confirmed, restarts, retries, reports, succeeds) in cases {
            let daemon = FakeDaemon::new(confirmed);
            let retried = Cell::new(0);
            let result = super::resolve_blocked_migration(outcome, interactive, &daemon, || {
                retried.set(retried.get() + 1);
                Ok(())
            })
            .await;
            assert_eq!(result.is_ok(), succeeds);
            assert_eq!(
                (daemon.restarts.get(), retried.get(), daemon.reports.get()),
                (restarts, retries, reports)
            );
        }
    }

    fn report_listener(
        socket: &Path,
        status: Option<axum::http::StatusCode>,
    ) -> (
        tokio::task::JoinHandle<std::io::Result<()>>,
        tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    ) {
        let (sent, received) = tokio::sync::mpsc::unbounded_channel();
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let router = axum::Router::new().route(
            "/api/daemon/replaced-binary",
            axum::routing::post(
                move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    sent.send(body).unwrap();
                    match status {
                        Some(status) => status,
                        None => std::future::pending().await,
                    }
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        (server, received)
    }

    #[tokio::test]
    async fn the_report_reaches_a_local_daemon_and_never_outlasts_its_bound() {
        use axum::http::StatusCode;
        const SHORT: Duration = Duration::from_millis(200);
        // (a listener is bound, its status (None never answers), the bound)
        let cases = [
            (false, None, SHORT),
            (true, Some(StatusCode::NOT_FOUND), Duration::from_secs(30)),
            (true, None, SHORT),
        ];
        for (listening, status, bound) in cases {
            let root = tempfile::tempdir().unwrap();
            let socket = root.path().join("api.sock");
            let listener = listening.then(|| report_listener(&socket, status));
            let started = Instant::now();
            super::send_replaced_binary_report(&socket, bound).await;
            assert!(started.elapsed() < bound + Duration::from_secs(1));
            let Some((server, mut received)) = listener else {
                continue;
            };
            server.abort();
            if status.is_some() {
                let report = received
                    .try_recv()
                    .expect("an answered report was received");
                assert_eq!(report["exe"], json!(std::env::current_exe().unwrap()));
                assert_eq!(
                    report["schema_version"],
                    crate::migrations::current_schema_version()
                );
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_remote_target_gets_no_report_of_the_local_binary() {
        let _home = crate::session::test_support::isolate_app_dir();
        let socket = crate::daemon::host_transport::local_socket_path().unwrap();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let (server, mut received) =
            report_listener(&socket, Some(axum::http::StatusCode::NO_CONTENT));
        for (remote, reports) in [(true, 0), (false, 1)] {
            // SAFETY: serialized; no other thread reads this variable meanwhile.
            unsafe {
                match remote {
                    true => std::env::set_var("AOE_DAEMON_URL", "https://remote.example"),
                    false => std::env::remove_var("AOE_DAEMON_URL"),
                }
            }
            super::LocalDaemon.report_refusal().await;
            let mut got = 0;
            while received.try_recv().is_ok() {
                got += 1;
            }
            assert_eq!(got, reports, "remote={remote}");
        }
        server.abort();
    }

    /// Drives the plain-TUI startup path with a migration the daemon blocks until restarted.
    async fn tui_startup(daemon: &FakeDaemon) -> (anyhow::Result<()>, u32) {
        let runs = std::sync::Arc::new(AtomicU32::new(0));
        let counted = runs.clone();
        let result = crate::tui::migrate_for_startup(
            move |_| {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    blocked()
                } else {
                    Ok(())
                }
            },
            true,
            daemon,
        )
        .await;
        (result, runs.load(Ordering::SeqCst))
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_explicit_remote_target_never_restarts_the_local_daemon() {
        // Both forms of the target: the env var and the `--daemon-url` flag adapter.
        for flag in [false, true] {
            // SAFETY: serialized; no other thread reads this variable meanwhile.
            unsafe {
                std::env::remove_var("AOE_DAEMON_URL");
                if flag {
                    crate::acp::client::discovery::export_daemon_url("https://remote.example");
                } else {
                    std::env::set_var("AOE_DAEMON_URL", "https://remote.example");
                }
            }
            let daemon = FakeDaemon::new(true);
            let (result, runs) = tui_startup(&daemon).await;
            unsafe { std::env::remove_var("AOE_DAEMON_URL") };
            assert!(result.unwrap_err().is::<DaemonBlocksMigration>());
            assert_eq!((daemon.restarts.get(), runs), (0, 1), "flag={flag}");
        }
    }

    #[test]
    fn restart_is_offered_only_to_a_person_with_a_local_managed_daemon() {
        use super::should_offer_restart;
        for (interactive, autostart_disabled, remote, managed, offered) in [
            (true, false, false, true, true),
            (false, false, false, true, false),
            (true, true, false, true, false),
            (true, false, true, true, false),
            (true, false, false, false, false),
        ] {
            assert_eq!(
                should_offer_restart(interactive, autostart_disabled, remote, managed),
                offered,
                "{interactive} {autostart_disabled} {remote} {managed}"
            );
        }
    }

    use super::*;

    #[test]
    fn live_and_ambiguous_daemon_identities_block_migrate() {
        assert!(refuse_while_daemon_runs(DaemonStatus::Absent).is_ok());
        assert!(refuse_while_daemon_runs(DaemonStatus::Unverified).is_err());
        let error = refuse_while_daemon_runs(DaemonStatus::Verified(4242))
            .unwrap_err()
            .to_string();
        assert!(error.contains("PID 4242") && error.contains("aoe serve --stop"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn explicit_migrate_fails_until_the_running_sandbox_stops() {
        use crate::migrations::v033_isolate_sandbox_content::{
            install_test_reconcile_probes, roots_ready,
        };
        use crate::session::config::container_config;
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let temporary = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let _environment = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = dirs::home_dir().unwrap();
        let app = crate::session::get_app_dir().unwrap();
        let project = temporary.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let mut instance = crate::session::Instance::new("codex", project.to_str().unwrap());
        instance.tool = "codex".to_owned();
        instance.sandbox_store_generation = 2;
        let config = crate::session::Config::default();
        let roots = container_config::sandbox_content_roots(
            "codex",
            None,
            &config.session,
            &home,
            &instance.id,
        )
        .unwrap();
        fs::create_dir_all(roots[0].path.join("sessions")).unwrap();
        fs::write(roots[0].path.join("sessions/original.jsonl"), b"original").unwrap();
        let mut row = serde_json::to_value(&instance).unwrap();
        row["sandbox_info"] = serde_json::json!({
            "enabled": true, "image": "fixture", "container_name": "aoe-sandbox-fixture"
        });
        fs::write(
            app.join("sessions.json"),
            serde_json::to_vec(&[row]).unwrap(),
        )
        .unwrap();
        fs::write(
            app.join(".schema_version"),
            crate::migrations::current_schema_version().to_string(),
        )
        .unwrap();
        crate::session::purge_owners::initialize(&app).unwrap();

        let probes = install_test_reconcile_probes(|_| Ok(true), |_| Ok(true), |_| Ok(Vec::new()));
        let args = super::MigrateArgs::default();
        let result = super::run(&args).await;
        assert!(!roots_ready(&app, &instance.id, "codex", &roots).unwrap());
        let error = result.unwrap_err().to_string();
        assert!(error.contains(&instance.id), "{error}");
        assert!(error.contains("aoe migrate"), "{error}");
        drop(probes);

        let _probes =
            install_test_reconcile_probes(|_| Ok(false), |_| Ok(true), |_| Ok(Vec::new()));
        super::run(&args).await.unwrap();
        assert!(roots_ready(&app, &instance.id, "codex", &roots).unwrap());
    }
}
