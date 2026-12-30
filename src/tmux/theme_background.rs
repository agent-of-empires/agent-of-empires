//! Gives the tmux windows aoe owns the background of aoe's theme, so tmux can answer an agent
//! that asks its terminal for light or dark, and tell it of a change (tmux 3.6 and later).

use std::cell::LazyCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::session::InputPane;
use super::TmuxCommandDeadline;
use crate::daemon::live::LiveOwnerKind as View;
use crate::daemon::PromptOrigin;
use crate::session::config::user_sets_window_style;
use crate::session::Config;
use crate::theme::ThemeAppearance;

/// The `window-style` aoe wrote, to tell it from the user's own.
const STYLE_OPTION: &str = "@aoe_theme_style";
/// The [`Source`] it was written for.
const SOURCE_OPTION: &str = "@aoe_theme_source";
const PAINTED: &str = "#{==:#{window-style},#{@aoe_theme_style}}";
/// tmux's default or aoe's own style. Any other is the user's and stays.
const OURS: &str = "#{&&:#{==:#{window-active-style},default},#{||:#{==:#{window-style},default},#{==:#{window-style},#{@aoe_theme_style}}}}";
/// A color can wait for the next poll, so a tmux that hangs is not waited for.
const SYNC_TIMEOUT: Duration = Duration::from_secs(2);
/// tmux refuses a command over 16 KiB. A window's update stays under 1 KiB.
const WINDOWS_PER_COMMAND: usize = 12;

/// Whether the Web asked for the last new session or took over a window since. New sessions start
/// with its theme.
static LAST_VIEW_IS_WEB: AtomicBool = AtomicBool::new(false);

fn last_view() -> View {
    if LAST_VIEW_IS_WEB.load(Ordering::Relaxed) {
        View::Web
    } else {
        View::Tui
    }
}

/// Start the session `client` asks for with the theme that client shows.
pub fn follow_client(client: PromptOrigin) {
    match client {
        PromptOrigin::Dashboard => LAST_VIEW_IS_WEB.store(true, Ordering::Relaxed),
        PromptOrigin::Tui | PromptOrigin::Cli => LAST_VIEW_IS_WEB.store(false, Ordering::Relaxed),
        _ => {}
    }
}

fn theme_name(view: View, config: &Config) -> String {
    match view {
        View::Tui => config.effective_theme_name(),
        View::Web => config.effective_web_theme_name(),
    }
}

/// The view a window follows and the theme it showed when aoe last looked.
struct Source {
    view: View,
    appearance: ThemeAppearance,
    theme: String,
}

impl Source {
    fn parse(value: &str) -> Option<Self> {
        let mut words = value.splitn(3, ' ');
        Some(Self {
            view: match words.next()? {
                "tui" => View::Tui,
                "web" => View::Web,
                _ => return None,
            },
            appearance: match words.next()? {
                "light" => ThemeAppearance::Light,
                "dark" => ThemeAppearance::Dark,
                _ => return None,
            },
            theme: words.next()?.to_owned(),
        })
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let view = match self.view {
            View::Tui => "tui",
            View::Web => "web",
        };
        let appearance = match self.appearance {
            ThemeAppearance::Light => "light",
            ThemeAppearance::Dark => "dark",
        };
        write!(f, "{view} {appearance} {}", self.theme)
    }
}

/// The theme a new session starts with, for the agents that read `COLORFGBG`.
pub(crate) fn launch_theme_name() -> String {
    theme_name(last_view(), &Config::load_or_warn())
}

/// Paint a session in the queue that creates it, before its agent can ask.
pub(super) fn append_launch_args(args: &mut Vec<String>, target: &str, config: &Config) {
    if user_sets_window_style() {
        return;
    }
    let view = last_view();
    let (source, style) = resolve(view, theme_name(view, config));
    args.push(";".to_owned());
    args.extend(if_shell(target, OURS, &paint(target, &style, &source)));
}

/// Takes aoe's color off, in the queue that attaches a terminal: that one answers for itself, and
/// may be transparent.
pub(super) fn clear_args(target: &str) -> [String; 6] {
    if_shell(target, PAINTED, &unset_style(target))
}

fn resolve(view: View, theme: String) -> (Source, String) {
    let loaded = crate::theme::load_theme(&theme);
    let appearance = crate::theme::resolved_appearance(&loaded);
    let [bg, fg] = [loaded.background, loaded.text].map(super::status_bar::color_to_tmux);
    let source = Source {
        view,
        appearance,
        theme,
    };
    (source, format!("bg={bg},fg={fg}"))
}

fn set(target: &str, option: &str, value: &str) -> String {
    let [target, value] = [target, value].map(InputPane::quoted);
    format!("set-option -w -t {target} {option} {value}")
}

fn unset_style(target: &str) -> String {
    let target = InputPane::quoted(target);
    format!("set-option -w -u -t {target} window-style")
}

fn paint(target: &str, style: &str, source: &Source) -> String {
    [
        set(target, "window-style", style),
        set(target, STYLE_OPTION, style),
        set(target, SOURCE_OPTION, &source.to_string()),
    ]
    .join(" ; ")
}

fn if_shell(target: &str, condition: &str, commands: &str) -> [String; 6] {
    ["if-shell", "-F", "-t", target, condition, commands].map(str::to_owned)
}

struct Window<'a> {
    id: &'a str,
    /// A terminal shows it directly, maybe linked into a session of the user.
    attached: bool,
    ours: bool,
    painted: bool,
    /// The view that holds the session's size.
    holder: Option<View>,
    session: &'a str,
    source: Option<Source>,
}

impl<'a> Window<'a> {
    fn parse(line: &'a str, now_ms: i64) -> Option<Self> {
        let mut fields = line.splitn(8, '|');
        let id = fields.next()?;
        let attached = fields.next()? != "0";
        let ours = fields.next()? == "1";
        let painted = fields.next()? == "1";
        let owner = fields.next()?;
        let heartbeat = fields.next()?.parse::<i64>().unwrap_or(0);
        let live = now_ms - heartbeat <= super::SIZE_OWNER_TTL.as_millis() as i64;
        Some(Self {
            id,
            attached,
            ours,
            painted,
            holder: View::from_owner_id(owner).filter(|_| live),
            session: fields.next()?,
            source: Source::parse(fields.next()?),
        })
    }

    /// The tmux command that brings this window up to date, if it isn't. `user_style` is whether
    /// tmux has a style of the user for all windows, `user_config` whether their config sets one.
    fn update(
        &self,
        config: &Config,
        user_style: bool,
        user_config: &LazyCell<bool>,
    ) -> Option<[String; 6]> {
        let current = self.source.as_ref().filter(|_| self.painted);
        let clear = || current.map(|_| clear_args(self.id));
        if user_style || !self.ours {
            return clear();
        }
        let held = self.source.as_ref().map(|source| source.view);
        let view = if self.attached {
            View::Tui
        } else {
            self.holder.or(held).unwrap_or_else(last_view)
        };
        let theme = theme_name(view, config);
        let settled = if self.attached {
            !self.painted && held == Some(view)
        } else {
            current.is_some_and(|source| source.view == view && source.theme == theme)
        };
        if settled {
            return None;
        }
        if **user_config {
            return clear();
        }
        if held != Some(view) {
            LAST_VIEW_IS_WEB.store(view == View::Web, Ordering::Relaxed);
        }
        let (source, style) = resolve(view, theme);
        let follow = set(self.id, SOURCE_OPTION, &source.to_string());
        Some(if self.attached {
            let commands = format!("{} ; {follow}", unset_style(self.id));
            if_shell(self.id, OURS, &commands)
        } else if current.is_some_and(|current| current.appearance == source.appearance) {
            // Another shade is not worth a redraw of the agent.
            if_shell(self.id, PAINTED, &follow)
        } else {
            let detached = format!("#{{&&:{OURS},#{{==:#{{window_active_clients}},0}}}}");
            if_shell(self.id, &detached, &paint(self.id, &style, &source))
        })
    }
}

/// Bring the windows of `session_ids`, the Home terminals and the page terminals up to date with
/// the theme, the view that holds each one, and any terminal attached to it.
pub fn sync(session_ids: &[impl AsRef<str>]) {
    let format = format!(
        "#{{window_id}}|#{{window_active_clients}}|{OURS}|{PAINTED}|#{{@aoe_size_owner}}|#{{@aoe_size_owner_hb}}|#{{session_name}}|#{{{SOURCE_OPTION}}}"
    );
    let mut scan = super::tmux_query_command();
    scan.args(["show-options", "-gwv", "window-style", ";"])
        .args(["show-options", "-gwv", "window-active-style", ";"])
        .args(["list-windows", "-a", "-F", &format]);
    let deadline = TmuxCommandDeadline::until(Instant::now() + SYNC_TIMEOUT);
    let output = match deadline.run(&mut scan) {
        Ok(output) if output.status.success() => output,
        _ => return,
    };
    let Ok(config) = Config::load() else {
        return;
    };
    let shared: Vec<String> = [
        super::home_terminal::name_prefix(),
        crate::plugin::page_terminal::name_prefix(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let now_ms = crate::time::Timestamp::now().as_millis();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let user_style = [lines.next(), lines.next()] != [Some("default"); 2];
    let user_config: LazyCell<bool> = LazyCell::new(user_sets_window_style);
    let updates: Vec<_> = lines
        .filter_map(|line| Window::parse(line, now_ms))
        .filter(|window| {
            let name = window.session;
            shared.iter().any(|prefix| name.starts_with(prefix))
                || session_ids
                    .iter()
                    .any(|id| super::is_owned_name(name, id.as_ref()))
        })
        .filter_map(|window| window.update(&config, user_style, &user_config))
        .collect();
    let run = |updates: &[[String; 6]]| {
        let args = updates.join(&";".to_owned());
        match deadline.run(super::tmux_command().args(args)) {
            Ok(output) if output.status.success() => None,
            Ok(output) => Some(String::from_utf8_lossy(&output.stderr).into_owned()),
            Err(error) => Some(error.to_string()),
        }
    };
    let error = updates
        .chunks(WINDOWS_PER_COMMAND)
        .filter_map(run)
        .reduce(|first, _| first);
    // Every poll tries again, so only the first failure in a row is worth a line.
    static FAILED: AtomicBool = AtomicBool::new(false);
    if !FAILED.swap(error.is_some(), Ordering::Relaxed) {
        if let Some(error) = error {
            tracing::warn!(target: "tmux.theme", %error, "could not set the theme background");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support::{isolate_app_dir_at, AppDirGuard};
    use crate::tmux::test_helpers::{pane_field, require_tmux, TmuxTestSession};
    use crate::tmux::{tmux_command, Session, SESSION_PREFIX, SIZE_OWNER_TTL};

    const ID: &str = "7ea0d15c";

    fn set_themes(tui: &str, web: &str) {
        let path = crate::session::config::config_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let config = format!("[theme]\nname = \"{tui}\"\nweb_name = \"{web}\"\n");
        std::fs::write(path, config).unwrap();
    }

    fn start() -> TmuxTestSession {
        let session = TmuxTestSession::from_name(format!("{SESSION_PREFIX}theme_{ID}"));
        let mut args = ["new-session", "-d", "-s", session.name(), "sleep 60"]
            .map(str::to_owned)
            .to_vec();
        let target = format!("={}:", session.name());
        append_launch_args(&mut args, &target, &Config::load().unwrap());
        tmux(&args);
        session
    }

    fn tmux<T: AsRef<std::ffi::OsStr>>(args: &[T]) {
        assert!(tmux_command().args(args).status().unwrap().success());
    }

    fn zinc_home() -> (tempfile::TempDir, AppDirGuard) {
        let home = tempfile::tempdir().unwrap();
        let app_dir = isolate_app_dir_at(home.path());
        set_themes("zinc", "");
        (home, app_dir)
    }

    fn style_of(theme: &str) -> String {
        resolve(View::Web, theme.to_owned()).1
    }

    fn window_style(session: &TmuxTestSession) -> String {
        pane_field(session.name(), "#{window-style}")
    }

    fn synced(session: &TmuxTestSession) -> String {
        sync(&[ID]);
        window_style(session)
    }

    #[test]
    #[serial_test::serial]
    fn a_window_follows_the_theme_of_the_view_that_holds_it() {
        require_tmux!();
        let _home = zinc_home();
        let window = start();
        assert_eq!(window_style(&window), style_of("zinc"));
        set_themes("light", "");
        assert_eq!(synced(&window), style_of("light"));
        set_themes("catppuccin-latte", "");
        assert_eq!(synced(&window), style_of("light"), "still light, no redraw");

        set_themes("light", "zinc");
        let session = Session::from_name(window.name());
        assert!(session.steal_size_owner("live-1"));
        assert_eq!(synced(&window), style_of("zinc"), "the Web holds it");
        assert!(session.steal_size_owner("tui-1-1"));
        assert!(!session.claim_size_owner("live-2", SIZE_OWNER_TTL));
        assert_eq!(synced(&window), style_of("light"), "the Web only looks");
    }

    /// tmux refuses the updates of this many windows in one command.
    #[test]
    #[serial_test::serial]
    fn sixty_windows_follow_the_theme() {
        require_tmux!();
        let _home = zinc_home();
        let session = start();
        let mut args = Vec::new();
        for _ in 1..60 {
            args.extend(["new-window", "-d", "-t", session.name(), "sleep 60", ";"]);
        }
        tmux(&args);
        sync(&[ID]);
        let format = "#{window-style}";
        let output = tmux_command()
            .args(["list-windows", "-t", session.name(), "-F", format])
            .output()
            .unwrap();
        let styles = String::from_utf8(output.stdout).unwrap();
        let zinc = style_of("zinc");
        assert_eq!(styles.lines().filter(|style| *style == zinc).count(), 60);
    }

    #[test]
    #[serial_test::serial]
    fn a_new_session_starts_with_the_theme_of_the_client_that_asked() {
        require_tmux!();
        let _home = zinc_home();
        set_themes("zinc", "light");
        for (client, theme) in [
            (PromptOrigin::Dashboard, "light"),
            (PromptOrigin::Tui, "zinc"),
        ] {
            follow_client(client);
            assert_eq!(window_style(&start()), style_of(theme));
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_attached_terminal_is_not_painted() {
        require_tmux!();
        let _home = zinc_home();
        let window = start();
        let wait_attached = |want| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while Session::from_name(window.name()).is_attached() != Some(want) {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        };
        let mut terminal = tmux_command()
            .args(["-C", "attach-session", "-t", window.name()])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        wait_attached(true);
        assert_eq!(synced(&window), "default");
        drop(terminal.stdin.take());
        terminal.wait().unwrap();
        wait_attached(false);
        assert_eq!(synced(&window), style_of("zinc"));
    }

    #[test]
    #[serial_test::serial]
    fn a_window_style_of_the_user_stays() {
        require_tmux!();
        let (home, _app_dir) = zinc_home();
        let conf = home.path().join(".tmux.conf");
        std::fs::write(&conf, "set -g window-style default\n").unwrap();
        let window = start();
        assert_eq!(synced(&window), "default");

        // A sourced file sets it after aoe painted the window.
        std::fs::remove_file(conf).unwrap();
        assert_eq!(synced(&window), style_of("zinc"));
        tmux(&["set-option", "-gw", "window-style", "bg=red"]);
        let style = synced(&window);
        tmux(&["set-option", "-gwu", "window-style"]);
        assert_eq!(style, "bg=red");
    }
}
