//! Terminal user interface.

mod app;
mod approval_poller;
mod boot_spinner;
pub(crate) mod clipboard;
pub(crate) mod companion_extension;
mod components;
pub mod dialogs;
pub mod diff;
mod draw_rate;
pub(crate) mod home;
mod host_title;
pub mod hyperlink;
mod image_pull;
pub(crate) mod links;
pub(crate) mod markdown;
pub(crate) mod message_time;
mod metrics_poller;
pub(crate) mod plugin_ui;
pub(crate) mod plugin_ui_poller;

mod first_run;
pub(crate) mod remote_home;
pub(crate) mod responsive;
mod sandbox_login_poller;
mod session_feed;
pub(crate) mod session_state;
pub mod settings;
pub(crate) mod structured_view;
mod suggestions;
mod telemetry;
mod worker;

pub(crate) use crate::theme as styles;
pub use app::*;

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

type StartupRuntime =
    std::result::Result<Option<session_feed::Prepared>, crate::cli::serve::LocalAutostartDisabled>;

/// Let the feed surface protocol skew with its pinned restart remedy.
fn retries_failed_startup(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::daemon::PinnedProtocolSkew>()
        .is_some()
}

fn detect_startup_tools(profile: &str) -> crate::tmux::AvailableTools {
    crate::tmux::AvailableTools::detect_on_path(&crate::session::config::effective_profile(profile))
}

pub async fn run(profile: &str, startup_warning: Option<String>) -> Result<()> {
    // `AOE_DAEMON_URL` makes this a pure client of a remote daemon.
    if let Some(endpoint) = crate::acp::client::discovery::discover_env() {
        let _ = startup_warning; // remote mode skips the local startup-warning channel
        let _ = profile;
        return remote_home::run_standalone(endpoint).await;
    }

    // Opening the store creates the profile directory, so refuse unknown names first.
    crate::session::require_known_profile(profile)?;

    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    migrate_for_startup(
        migrations::run_migrations_with,
        interactive,
        &crate::cli::migrate::LocalDaemon,
    )
    .await?;

    if !crate::tmux::is_tmux_available() {
        eprintln!("Error: tmux not found in PATH");
        eprintln!();
        eprintln!("Agent of Empires requires tmux. Install with:");
        eprintln!("  brew install tmux     # macOS");
        eprintln!("  apt install tmux      # Debian/Ubuntu");
        eprintln!("  pacman -S tmux        # Arch");
        std::process::exit(1);
    }

    let available_tools = detect_startup_tools(profile);

    // Without a tty the event loop would busy-loop after the parent terminal dies.
    if !io::stdin().is_terminal() {
        anyhow::bail!("stdin is not a terminal; aoe requires an interactive TTY");
    }

    let startup_runtime = match crate::cli::daemon_start::ensure_native_daemon(profile).await {
        Ok(endpoint) => Ok(session_feed::prepare(endpoint, profile).await.ok()),
        Err(error) if error.is::<crate::cli::serve::LocalAutostartDisabled>() => {
            Err(crate::cli::serve::LocalAutostartDisabled)
        }
        Err(error) if retries_failed_startup(&error) => Ok(None),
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
    let result = app.run(&mut terminal, startup_runtime).await;
    let browser_handoff = app.take_browser_handoff();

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
    if let (Ok(()), Some(handoff)) = (&result, browser_handoff) {
        first_run::hand_off_to_browser(profile, handoff).await;
    }
    result
}

#[cfg(test)]
mod startup_tests {
    use super::{detect_startup_tools, retries_failed_startup};

    #[test]
    #[serial_test::serial]
    fn all_profiles_startup_diagnoses_the_default_profile() {
        let _home = crate::session::test_support::isolate_app_dir();
        std::fs::write(
            crate::session::config::config_path().unwrap(),
            r#"
default_profile = "work"
[session.custom_agents]
global-wrap = "global-wrapper"
"#,
        )
        .unwrap();
        std::fs::write(
            crate::session::get_profile_dir("work")
                .unwrap()
                .join("config.toml"),
            r#"
[session.custom_agents]
profile-wrap = "profile-wrapper"
[session.agent_acp_cmd]
profile-wrap = "profile-wrapper"
[session.agent_execution_as]
profile-wrap = "claude"
"#,
        )
        .unwrap();
        let logs = crate::session::test_support::LogCapture::start();
        let tools = detect_startup_tools("");
        assert!(logs
            .contents()
            .contains("agent_clear_alias: 'profile-wrap' runs Claude Code"));
        assert!(tools
            .available_list()
            .iter()
            .any(|tool| tool == "global-wrap"));
        assert!(!tools
            .available_list()
            .iter()
            .any(|tool| tool == "profile-wrap"));
    }

    #[test]
    fn startup_retries_protocol_skew_but_not_disabled_autostart() {
        let skew = anyhow::Error::from(crate::daemon::PinnedProtocolSkew {
            message: "Daemon predates this aoe".into(),
            summary: "Daemon outdated".into(),
            remedy: None,
        })
        .context("ensuring the daemon");
        assert!(retries_failed_startup(&skew));
        let absent = anyhow::Error::from(crate::cli::serve::LocalAutostartDisabled);
        assert!(!retries_failed_startup(&absent));
    }
}
