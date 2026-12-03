//! Terminal user interface.

mod app;
mod approval_poller;
mod boot_spinner;
pub(crate) mod clipboard;
mod components;
pub mod dialogs;
pub mod diff;
mod draw_rate;
pub(crate) mod home;
mod host_title;
pub mod hyperlink;
pub(crate) mod links;
pub(crate) mod markdown;
mod metrics_poller;
pub(crate) mod plugin_ui;
pub(crate) mod plugin_ui_poller;

pub(crate) mod remote_home;
mod remote_terminal;
pub(crate) mod responsive;
mod sandbox_login_poller;
mod session_feed;
pub mod settings;
#[cfg(unix)]
mod ssh_clipboard;
#[cfg(unix)]
mod ssh_input;
#[cfg(unix)]
mod ssh_pty;
#[cfg(unix)]
mod ssh_remote;
pub(crate) mod structured_view;
pub(crate) mod styles;
mod suggestions;
mod telemetry;
mod worker;

pub use app::*;

pub async fn run_ssh_remote(
    host: &str,
    socket: Option<&std::path::Path>,
    binary: Option<&std::path::Path>,
    picker: bool,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    return ssh_remote::run(host, socket, binary, picker).await;
    #[cfg(not(unix))]
    {
        let _ = (host, socket, binary, picker);
        anyhow::bail!("SSH remote access currently requires Linux or macOS")
    }
}

/// Run only the host-side Client. The existing Daemon and schema are never changed here.
pub async fn run_ssh_host(clipboard: std::path::PathBuf, socket: std::path::PathBuf) -> Result<()> {
    #[cfg(unix)]
    {
        anyhow::ensure!(
            crate::acp::client::discovery::discover_env().is_none(),
            "unset AOE_DAEMON_URL on the SSH host before opening its native interface"
        );
        crate::migrations::assert_schema_current()?;
        let expected = crate::daemon::host_transport::local_socket_path()?;
        anyhow::ensure!(socket == expected, "host UI binary and daemon socket use different app namespaces; choose a matching --remote-binary");
        ssh_clipboard::configure(clipboard)?;
        let profile = crate::session::config::resolve_default_profile();
        run_native(&profile, None, true).await
    }
    #[cfg(not(unix))]
    {
        let _ = (clipboard, socket);
        anyhow::bail!("SSH UI requires Linux or macOS")
    }
}

/// Re-enter one libtest case in a private, killable process. Output stays off
/// the terminal, including OSC52 sequences emitted by clipboard tests.
#[cfg(test)]
fn isolated_test_process(test: &str, timeout: std::time::Duration) -> bool {
    use std::process::{Command, Stdio};
    let _env = crate::session::test_support::EnvGuard::read_lock();
    const CHILD: &str = "AOE_TUI_TEST_CHILD";
    const ENTERED: &str = "AOE_TUI_TEST_ENTERED";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        std::fs::write(std::env::var_os(ENTERED).expect("child entry path"), test)
            .expect("acknowledge selected test");
        return true;
    }
    let home = tempfile::tempdir().expect("private child home");
    let socket = home.path().join("tmux.sock");
    let entered = home.path().join("entered");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD, test)
        .env(ENTERED, &entered)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CACHE_HOME", home.path())
        .env("TMPDIR", home.path())
        .env("AOE_TMUX_SOCKET", &socket)
        .env_remove("TMUX")
        .stdin(Stdio::null());
    let result = crate::process::run_with_timeout_process_group(&mut command, timeout);
    // tmux daemonizes out of the child's process group; reap its private
    // server after both normal exit and watchdog termination.
    if socket.exists() {
        let mut cleanup = Command::new("tmux");
        cleanup
            .arg("-S")
            .arg(&socket)
            .arg("kill-server")
            .stdin(Stdio::null());
        let cleanup = crate::process::run_with_timeout(&mut cleanup, timeout)
            .expect("kill private tmux server")
            .expect("private tmux cleanup timed out");
        assert!(cleanup.status.success(), "private tmux cleanup failed");
    }
    let output = result
        .expect("spawn isolated test")
        .expect("isolated test watchdog expired");
    assert!(
        output.status.success(),
        "isolated test failed: {:?}\n{:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(entered).expect("selected test did not run"),
        test
    );
    false
}

/// Hidden `aoe __vt-pipe <socket>` helper: copies the pane's piped output to the socket.
#[cfg(unix)]
pub fn run_vt_pipe(socket: &str) -> std::io::Result<()> {
    crate::tmux::vt::run_pipe(socket)
}

#[cfg(not(unix))]
pub fn run_vt_pipe(_socket: &str) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "__vt-pipe is unix-only",
    ))
}

use anyhow::Result;
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen, SetTitle,
    },
};
use ratatui::prelude::*;
use std::io::{self, IsTerminal};

use crate::migrations;

/// Mouse capture needs both the `session.mouse_capture` setting and no
/// `AOE_MOUSE_CAPTURE=0|false` opt-out.
pub fn mouse_capture_requested(session: &crate::session::config::SessionConfig) -> bool {
    session.mouse_capture && env_mouse_capture_allows()
}

/// The legacy `AOE_MOUSE_CAPTURE` opt-out: `0`/`false` disables capture, any
/// other value (or an unset var) leaves it enabled. Kept as a backstop to
/// the Settings toggle.
fn env_mouse_capture_allows() -> bool {
    std::env::var("AOE_MOUSE_CAPTURE")
        .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false")))
        .unwrap_or(true)
}

/// RAII guard for the TUI's terminal mode. `enter` turns on raw mode, the
/// alternate screen, bracketed paste, the kitty keyboard protocol
/// `DISAMBIGUATE_ESCAPE_CODES` flag (so `Shift+Enter` arrives as a distinct
/// `KeyEvent` instead of collapsing to bare CR, #2362), and (when requested)
/// mouse capture; the `Drop` impl reverses all of it. Because it runs on drop,
/// the terminal is restored on EVERY exit path, including a panic mid-render,
/// where the old inline teardown was skipped and left the terminal wedged (raw
/// mode / mouse reporting / enhancement stack stuck on). Drop is best-effort
/// and never panics.
///
/// The kitty-enhancement pop depends on Rust's default `panic = "unwind"`. A future
/// profile that sets `panic = "abort"` would skip every Drop here and leak
/// raw mode, alt screen, paste, mouse, and the enhancement stack into the
/// user's shell; recovery from a leaked enhancement stack is
/// `printf '\e[<1u'`. Same exposure as a SIGKILL/SIGSEGV mid-TUI.
struct TerminalGuard {
    /// Whether to emit `DisableMouseCapture` on teardown. Mirrors the startup
    /// gate: under Mosh we never enable capture, so we must not disable it
    /// either; otherwise we always disable (a mid-session settings toggle can
    /// turn it on after startup, so we can't gate on the startup value).
    disable_mouse: bool,
}

impl TerminalGuard {
    fn enter(enable_mouse: bool, mosh_active: bool) -> Result<Self> {
        // Roll back partial state so a failed enter never wedges the shell.
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        if enable_mouse {
            if let Err(err) = execute!(stdout, EnableMouseCapture) {
                let _ = execute!(stdout, LeaveAlternateScreen, DisableBracketedPaste);
                let _ = disable_raw_mode();
                return Err(err.into());
            }
        }
        // Kitty DISAMBIGUATE_ESCAPE_CODES makes Shift+Enter distinct from Enter;
        // other terminals ignore it. No support probe: it can stall startup for
        // 2s. Other flags would change key event shapes. Best-effort.
        #[cfg(unix)]
        if let Err(err) = execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        ) {
            tracing::debug!(
                target: "tui.input",
                "kitty keyboard enhancement push failed (Shift+Enter will submit instead of inserting newline): {err}",
            );
        }
        Ok(Self {
            disable_mouse: !mosh_active,
        })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        // Pop the kitty stack first so the shell never inherits it.
        #[cfg(unix)]
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
        let _ = disable_raw_mode();
        if self.disable_mouse {
            let _ = execute!(stdout, DisableMouseCapture);
        }
        let _ = execute!(
            stdout,
            LeaveAlternateScreen,
            DisableBracketedPaste,
            crossterm::cursor::Show,
        );
        if host_title::take_emitted() {
            let _ = execute!(stdout, SetTitle(host_title::FALLBACK_TITLE));
        }
    }
}

/// Clear the screen and force a full redraw on the next frame, without the
/// `ESC[6n` cursor-position round-trip that ratatui's `Terminal::clear` does.
///
/// ratatui 0.30's `Terminal::clear` snapshots the cursor via
/// `get_cursor_position` before clearing. That read shares crossterm's internal
/// event reader with our live `EventStream`; around stream lifecycle changes the
/// reader's poll wakes early and the cursor read completes with no matching
/// event, which surfaces as "cursor position could not be read within a normal
/// duration" (an immediate 0 ms failure, not the 2 s timeout the message
/// implies). Clearing the backend directly via `clear_region(ClearType::All)`
/// (the same call ratatui's Fullscreen `clear_viewport` issues) and resetting
/// the diff baseline repaints every cell on the next `draw` with no cursor
/// query.
///
/// A free function rather than an `App` method so both the local home view and
/// the remote home view route through one definition, keeping the "no clear
/// path calls `get_cursor_position`" invariant true across the whole TUI.
/// `ClearType::All` is correct for the `Viewport::Fullscreen` the TUI uses; an
/// inline or fixed viewport would need a different clear.
pub(crate) fn clear_terminal<B: Backend>(terminal: &mut Terminal<B>) -> Result<(), B::Error> {
    terminal
        .backend_mut()
        .clear_region(ratatui::backend::ClearType::All)?;
    // Reset both buffers so the next draw diffs against an empty baseline and
    // repaints the whole viewport.
    terminal.current_buffer_mut().reset();
    terminal.swap_buffers();
    Ok(())
}

/// Run `migrate` behind the boot spinner, then offer a daemon restart if one
/// blocked it. The spinner writes nothing unless a migration reports progress.
pub(crate) async fn migrate_for_startup(
    migrate: impl Fn(Option<migrations::progress::Reporter>) -> Result<()> + Send + Sync + 'static,
    interactive: bool,
    daemon: &impl crate::cli::migrate::RestartPrompt,
) -> Result<()> {
    let migrate = std::sync::Arc::new(migrate);
    let console = std::sync::Arc::new(std::sync::Mutex::new(
        migrations::progress::ConsoleProgress::default(),
    ));
    let reporter: migrations::progress::Reporter = {
        let console = console.clone();
        std::sync::Arc::new(move |event| {
            console
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .apply(event);
        })
    };
    let migration_handle = tokio::task::spawn_blocking({
        let migrate = migrate.clone();
        move || migrate(Some(reporter))
    });
    tokio::pin!(migration_handle);
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(120));
    let mut frame = 0usize;
    let mut spinner = boot_spinner::BootSpinner::default();
    let outcome = loop {
        tokio::select! {
            result = &mut migration_handle => {
                let mut console = console.lock().unwrap_or_else(|e| e.into_inner());
                let _ = spinner.finish(&mut io::stdout(), &mut console);
                drop(console);
                break result?;
            }
            _ = tick.tick() => {
                let width = crate::terminal::get_size().map_or(80, |(w, _)| w as usize);
                let mut console = console.lock().unwrap_or_else(|e| e.into_inner());
                let _ = spinner.draw(&mut io::stdout(), &mut console, frame, width);
                frame += 1;
            }
        }
    };
    crate::cli::migrate::resolve_blocked_migration(outcome, interactive, daemon, || {
        migrate(Some(crate::cli::migrate::stderr_reporter()))
    })
    .await
}

/// The TUI is a Daemon client and refuses to open without one. A Daemon that answers in
/// another protocol still opens it, so Connections can offer its in-place restart.
fn opens_despite_startup_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::daemon::PinnedProtocolSkew>()
        .is_some()
}

pub async fn run(profile: &str, startup_warning: Option<String>) -> Result<()> {
    run_native(profile, startup_warning, false).await
}

async fn run_native(profile: &str, startup_warning: Option<String>, ssh_host: bool) -> Result<()> {
    // `AOE_DAEMON_URL` makes this a pure client of a remote daemon.
    if let Some(endpoint) = crate::acp::client::discovery::discover_env() {
        let _ = startup_warning; // remote mode skips the local startup-warning channel
        let _ = profile;
        return remote_home::run_standalone(endpoint).await;
    }

    // Opening the store creates the profile directory, so refuse unknown names first.
    crate::session::require_known_profile(profile)?;

    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    if !ssh_host {
        migrate_for_startup(
            migrations::run_migrations_with,
            interactive,
            &crate::cli::migrate::LocalDaemon,
        )
        .await?;
    }

    if !crate::tmux::is_tmux_available() {
        eprintln!("Error: tmux not found in PATH");
        eprintln!();
        eprintln!("Agent of Empires requires tmux. Install with:");
        eprintln!("  brew install tmux     # macOS");
        eprintln!("  apt install tmux      # Debian/Ubuntu");
        eprintln!("  pacman -S tmux        # Arch");
        std::process::exit(1);
    }

    let available_tools = crate::tmux::AvailableTools::detect_on_path();

    // Without a tty the event loop would busy-loop after the parent terminal dies.
    if !io::stdin().is_terminal() {
        anyhow::bail!("stdin is not a terminal; aoe requires an interactive TTY");
    }

    // A connection that fails after the Daemon is reached is retried, and shown, by the feed.
    let prepared = match crate::acp::client::daemon_manager::ensure_native_daemon(profile).await {
        Ok(endpoint) => session_feed::prepare(endpoint, profile).await.ok(),
        Err(error) if !ssh_host && opens_despite_startup_error(&error) => None,
        Err(error) => return Err(error.context("aoe needs its Daemon and could not reach one")),
    };

    // Mosh mangles mouse-tracking escapes, so capture stays off under it.
    // `App` re-resolves the config so a mid-session toggle still applies.
    let mosh_active = std::env::var_os("MOSH_CONNECTION").is_some();
    // Resolve once for the startup enable; `App` re-resolves on its own reload
    // cadence so a mid-session settings toggle still applies.
    let startup_session_config = crate::session::resolve_config(profile)
        .map(|c| c.session)
        .unwrap_or_default();
    let enable_mouse = mouse_capture_requested(&startup_session_config) && !mosh_active;
    let _terminal_guard = TerminalGuard::enter(enable_mouse, mosh_active)?;

    // Config warnings have no tracing subscriber in TUI mode, so they surface
    // as a dialog. Known before `App::new` so first-run dialogs are suppressed
    // and a malformed config.toml isn't overwritten with defaults.
    let combined_warning = match (
        startup_warning,
        crate::session::collect_startup_config_warnings(profile),
    ) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    // Without file watching, the 5s heartbeat is the only reload signal.
    let file_watch = crate::file_watch::FileWatchService::new().unwrap_or_else(|e| {
        tracing::warn!(
            target: "tui.file_watch",
            error = %e,
            "FileWatchService::new failed; live propagation disabled, falling back to 5s heartbeat"
        );
        crate::file_watch::FileWatchService::noop()
    });

    let mut app = App::new(
        profile,
        available_tools,
        combined_warning.is_some(),
        mosh_active,
        file_watch,
    )?;
    if let Some(warning) = combined_warning {
        app.show_startup_warning(&warning);
    }
    // Shares the hyperlink map the renderer fills.
    let backend = crate::tui::hyperlink::HyperlinkBackend::new(io::stdout(), app.hyperlink_cells());
    let mut terminal = Terminal::new(backend)?;
    let result = app.run(&mut terminal, prepared).await;

    crate::session::clear_tui_heartbeat();

    // `_terminal_guard` restores the terminal on drop.
    drop(terminal);
    drop(_terminal_guard);
    if telemetry::consent_in_flight() {
        eprintln!("Waiting for the Daemon to save the telemetry setting…");
    }
    if let Some(message) = telemetry::finish_pending_consent().await {
        eprintln!("{message}");
    }
    result
}

#[cfg(test)]
mod clear_terminal_tests {
    use super::clear_terminal;
    use ratatui::{backend::TestBackend, buffer::Cell, widgets::Paragraph, Terminal};

    fn all_blank(terminal: &Terminal<TestBackend>) -> bool {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .all(|c| c == &Cell::default())
    }

    /// The diff baseline must reset too, or an identical redraw paints nothing.
    #[test]
    fn clears_backend_and_repaints_on_next_identical_draw() {
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();

        terminal
            .draw(|f| f.render_widget(Paragraph::new("HELLO"), f.area()))
            .unwrap();
        assert!(!all_blank(&terminal), "draw should paint the backend");

        clear_terminal(&mut terminal).unwrap();
        assert!(
            all_blank(&terminal),
            "clear_terminal should wipe the backend"
        );

        terminal
            .draw(|f| f.render_widget(Paragraph::new("HELLO"), f.area()))
            .unwrap();
        assert!(!all_blank(&terminal), "redraw after clear must repaint");
    }
}

#[cfg(test)]
mod mouse_capture_tests {
    use super::mouse_capture_requested;
    use crate::session::config::SessionConfig;
    use crate::session::test_support::EnvGuard;
    use serial_test::serial;

    fn session_with(mouse_capture: bool) -> SessionConfig {
        SessionConfig {
            mouse_capture,
            ..SessionConfig::default()
        }
    }

    #[test]
    #[serial]
    fn enabled_config_without_env_requests_capture() {
        let _g = EnvGuard::unset(&["AOE_MOUSE_CAPTURE"]);
        assert!(mouse_capture_requested(&session_with(true)));
    }

    #[test]
    #[serial]
    fn disabled_config_opts_out_even_without_env() {
        let _g = EnvGuard::unset(&["AOE_MOUSE_CAPTURE"]);
        assert!(!mouse_capture_requested(&session_with(false)));
    }

    #[test]
    #[serial]
    fn env_zero_still_wins_over_enabled_config() {
        // The pre-existing AOE_MOUSE_CAPTURE=0 escape hatch keeps working
        // even though the config defaults to enabled (#1346).
        let _g = EnvGuard::set(&[("AOE_MOUSE_CAPTURE", "0")]);
        assert!(!mouse_capture_requested(&session_with(true)));
    }

    #[test]
    #[serial]
    fn env_true_does_not_re_enable_disabled_config() {
        let _g = EnvGuard::set(&[("AOE_MOUSE_CAPTURE", "1")]);
        assert!(!mouse_capture_requested(&session_with(false)));
    }
}

#[cfg(test)]
mod startup_tests {
    use super::opens_despite_startup_error;

    #[test]
    fn only_a_protocol_skew_opens_without_a_usable_daemon() {
        let skew = anyhow::Error::from(crate::daemon::PinnedProtocolSkew {
            message: "Daemon predates this aoe".into(),
            summary: "Daemon outdated".into(),
            remedy: None,
        })
        .context("ensuring the daemon");
        assert!(opens_despite_startup_error(&skew));
        let absent = anyhow::anyhow!("Local daemon autostart is disabled");
        assert!(!opens_despite_startup_error(&absent));
    }
}
