//! Gives the tmux windows aoe owns the background of aoe's theme, so tmux can answer an agent
//! that asks its terminal for light or dark, and tell it of a change (tmux 3.6 and later).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::session::{InputPane, Session, OWN_LINKS};
use super::session_kind::{SessionKind, KIND_OPTION};
use super::TmuxCommandDeadline;
use crate::daemon::live::LiveOwnerKind as View;
use crate::daemon::PromptOrigin;
use crate::session::config::user_sets_window_style;
use crate::session::Config;
use crate::theme::ThemeAppearance;

/// The `window-style` aoe wrote, to tell it from the user's own.
const STYLE_OPTION: &str = "@aoe_theme_style";
/// The last owner of the session's size, whose theme the session follows.
pub(super) const HOLDER_OPTION: &str = "@aoe_theme_holder";
const PAINTED: &str = "#{==:#{window-style},#{@aoe_theme_style}}";
/// A color can wait for the next poll, so a tmux that hangs is not waited for.
const SYNC_TIMEOUT: Duration = Duration::from_secs(2);
/// tmux refuses a command over 16 KiB. A window's update stays under 1 KiB.
const WINDOWS_PER_COMMAND: usize = 12;

/// A window that is aoe's alone, in a session no terminal shows, and without a style of the user.
fn may_paint() -> String {
    let attached = "#{?session_grouped,#{session_group_attached},#{session_attached}}";
    let free = format!("#{{&&:#{{==:{attached},0}},#{{==:#{{window-active-style}},default}}}}");
    let unstyled = format!("#{{||:#{{==:#{{window-style}},default}},{PAINTED}}}");
    format!("#{{&&:{OWN_LINKS},#{{&&:{free},{unstyled}}}}}")
}

/// The view a session starts with. Only the dashboard has a theme of its own.
pub(crate) fn view_of(client: PromptOrigin) -> View {
    match client {
        PromptOrigin::Dashboard => View::Web,
        _ => View::Tui,
    }
}

/// The theme name and style last loaded for each view. A poll loads a theme only when its name
/// changes, since a broken custom theme logs a warning each time.
static LOADED: parking_lot::Mutex<[Option<(String, String)>; 2]> =
    parking_lot::Mutex::new([None, None]);

fn theme_name(view: View, config: &Config) -> String {
    match view {
        View::Tui => config.effective_theme_name(),
        View::Web => config.effective_web_theme_name(),
    }
}

fn load_style(view: View, config: &Config) -> String {
    let name = theme_name(view, config);
    let theme = crate::theme::load_theme(&name);
    let [bg, fg] = [theme.background, theme.text].map(super::status_bar::color_to_tmux);
    let style = format!("bg={bg},fg={fg}");
    LOADED.lock()[view as usize] = Some((name, style.clone()));
    style
}

fn polled_style(view: View, config: &Config) -> String {
    let loaded = LOADED.lock()[view as usize].clone();
    match loaded {
        Some((name, style)) if name == theme_name(view, config) => style,
        _ => load_style(view, config),
    }
}

/// What tmux tells an agent about `style`, by its own formula (`colour_totheme`).
fn appearance_of(style: &str) -> ThemeAppearance {
    let rgb = style
        .strip_prefix("bg=#")
        .and_then(|rest| u32::from_str_radix(rest.get(..6)?, 16).ok())
        .unwrap_or_default();
    let sum: u32 = rgb.to_be_bytes().map(u32::from).iter().sum();
    if sum > 382 {
        ThemeAppearance::Light
    } else {
        ThemeAppearance::Dark
    }
}

fn launch_style(view: View) -> String {
    load_style(view, &Config::load_or_warn())
}

/// Light or dark for a program started from `view`, as tmux will answer it.
pub(crate) fn appearance(view: View) -> ThemeAppearance {
    appearance_of(&launch_style(view))
}

/// Chain the TUI's color onto the queue that creates `target`.
pub(crate) fn append_launch_args(args: &mut Vec<String>, target: &str) {
    if !user_sets_window_style() {
        args.push(";".to_owned());
        let commands = paint(target, &launch_style(View::Tui));
        args.extend(if_shell(target, &may_paint(), &commands));
    }
}

/// A line for the script that launches an agent. The creating queue would be too late: a hook of
/// the user can hold it while the agent already asks.
pub(super) fn launch_line(target: &str, view: View) -> String {
    if user_sets_window_style() {
        return String::new();
    }
    let holder = match view {
        View::Web => "live-",
        View::Tui => "tui-",
    };
    let session = InputPane::quoted(target);
    let commands = format!(
        "{} ; set-option -t {session} {HOLDER_OPTION} {holder}",
        paint(target, &launch_style(view))
    );
    let words = if_shell(target, &may_paint(), &commands)
        .map(|word| crate::session::environment::shell_escape_script_word(&word));
    format!("tmux {} </dev/null >/dev/null 2>&1\n", words.join(" "))
}

/// Takes aoe's color off. Chained after the command that attaches a terminal: that one answers
/// for itself, and may be transparent. Not before it, where a hook of the user could hold the
/// queue between the checks of an attach and the attach.
pub(super) fn clear_args(target: &str) -> [String; 6] {
    let target_word = InputPane::quoted(target);
    let unset = format!("set-option -w -u -t {target_word} window-style");
    if_shell(target, PAINTED, &unset)
}

fn paint(target: &str, style: &str) -> String {
    let [target, style] = [target, style].map(InputPane::quoted);
    format!(
        "set-option -w -t {target} window-style {style} ; \
         set-option -w -t {target} {STYLE_OPTION} {style}"
    )
}

fn if_shell(target: &str, condition: &str, commands: &str) -> [String; 6] {
    ["if-shell", "-F", "-t", target, condition, commands].map(str::to_owned)
}

/// The command that brings a window up to date, if it isn't. `painted` is aoe's color on it, or
/// empty; `want` is the color it should have, if any, while `holder` is the last one.
fn update(target: &str, painted: &str, holder: &str, want: Option<&str>) -> Option<[String; 6]> {
    let Some(want) = want else {
        return (!painted.is_empty()).then(|| clear_args(target));
    };
    // Another shade is not worth a redraw of the agent.
    let settled = !painted.is_empty() && appearance_of(painted) == appearance_of(want);
    let holder = Session::tmux_format_literal(holder);
    let same_holder = format!("#{{==:#{{{HOLDER_OPTION}}},{holder}}}");
    let condition = format!("#{{&&:{same_holder},{}}}", may_paint());
    (!settled).then(|| if_shell(target, &condition, &paint(target, want)))
}

/// Bring the windows of `session_ids`, the Home terminals and the page terminals up to date with
/// the theme of the view that last held each one.
pub fn sync(session_ids: &[impl AsRef<str>]) {
    let may_paint = may_paint();
    // A bare window id can resolve to another session of its group, which has no holder.
    let format = format!(
        "#{{session_id}}:#{{window_id}}|#{{?{PAINTED},#{{{STYLE_OPTION}}},}}|{may_paint}|#{{{KIND_OPTION}}}|#{{{HOLDER_OPTION}}}|#{{session_name}}"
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
    let shared = [
        (
            SessionKind::HomeTerminal,
            super::home_terminal::name_prefix(),
        ),
        (
            SessionKind::Page,
            crate::plugin::page_terminal::name_prefix(),
        ),
    ];
    // An agent's title can give it a name with a shared prefix, so the kind decides.
    let is_own = |kind: &str, name: &str| {
        shared.iter().any(|(shared, prefix)| {
            SessionKind::from_marker(kind) == Some(*shared)
                && prefix.as_ref().is_ok_and(|prefix| name.starts_with(prefix))
        }) || session_ids
            .iter()
            .any(|id| super::is_owned_name(name, id.as_ref()))
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let user_style =
        [lines.next(), lines.next()] != [Some("default"); 2] || user_sets_window_style();
    let updates: Vec<_> = lines
        .filter_map(|line| {
            let mut fields = line.splitn(6, '|');
            let [target, painted, free, kind, holder, name] =
                std::array::from_fn(|_| fields.next());
            if !is_own(kind?, name?) {
                return None;
            }
            let holder = holder?;
            let view = View::from_owner_id(holder).unwrap_or(View::Tui);
            let want = (free? == "1" && !user_style).then(|| polled_style(view, &config));
            update(target?, painted?, holder, want.as_deref())
        })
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
    use crate::tmux::test_helpers::{
        create_grouped_session, pane_field, require_tmux, TmuxTestSession,
    };
    use crate::tmux::{append_session_kind_args, tmux_command, SESSION_PREFIX};

    const ID: &str = "7ea0d15c";

    fn set_themes(tui: &str, web: &str) {
        let path = crate::session::config::config_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let config = format!("[theme]\nname = \"{tui}\"\nweb_name = \"{web}\"\n");
        std::fs::write(path, config).unwrap();
    }

    fn start_named(name: String, kind: SessionKind) -> TmuxTestSession {
        let session = TmuxTestSession::from_name(name);
        let mut args = ["new-session", "-d", "-s", session.name(), "sleep 60"]
            .map(str::to_owned)
            .to_vec();
        append_session_kind_args(&mut args, session.name(), kind);
        tmux(&args);
        session
    }

    fn start() -> TmuxTestSession {
        start_named(format!("{SESSION_PREFIX}theme_{ID}"), SessionKind::Agent)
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

    fn style_of(theme: &str) -> &'static str {
        match theme {
            "zinc" => "bg=#1f1f1f,fg=#e5e5e5",
            _ => "bg=#faf9f5,fg=#1f1e1d",
        }
    }

    fn window_style(session: &TmuxTestSession) -> String {
        pane_field(session.name(), "#{window-style}")
    }

    fn synced(session: &TmuxTestSession) -> String {
        sync(&[ID]);
        window_style(session)
    }

    /// The program asks as its first act, and only its answer lets the user's hook, and with it
    /// the creating queue, go on.
    #[test]
    #[serial_test::serial]
    fn an_agent_finds_the_theme_of_its_client_at_its_first_question() {
        require_tmux!();
        let (home, _app_dir) = zinc_home();
        set_themes("zinc", "light");
        let _keep = start_named("theme_hooks".to_owned(), SessionKind::Agent);
        let [answer, gate, held] = ["answer", "gate", "held"].map(|name| home.path().join(name));
        let hold = format!(
            "run-shell 'for i in $(seq 1500); do [ -e {} ] && : > {} && break; sleep .02; done'",
            gate.display(),
            held.display()
        );
        tmux(&["set-hook", "-g", "after-new-session", &hold]);
        let ask = format!(
            "stty raw -echo min 0 time 50; printf '\\033]11;?\\033\\\\'; \
             {{ dd bs=1 count=23 2>/dev/null; printf ' %s' \"$COLORFGBG\"; }} > {}; \
             : > {}; sleep 60",
            answer.display(),
            gate.display()
        );
        let session = TmuxTestSession::from_name(format!("{SESSION_PREFIX}theme_{ID}"));
        let created = Session::from_name(session.name()).create_with_pane_spawn(
            "/",
            Some(&ask),
            None,
            "default",
            &[],
            &[],
            None,
            PromptOrigin::Dashboard,
            std::process::Command::spawn,
        );
        tmux(&["set-hook", "-gu", "after-new-session"]);
        created.unwrap();
        assert!(
            held.exists(),
            "the hook gave up before the program had answered"
        );
        let answer = std::fs::read_to_string(&answer).unwrap();
        assert_eq!(answer, "\u{1b}]11;rgb:fafa/f9f9/f5f5 0;15");
        assert_eq!(synced(&session), style_of("light"), "no view held it yet");
    }

    #[test]
    #[serial_test::serial]
    fn a_window_follows_the_theme_of_the_view_that_held_it_last() {
        require_tmux!();
        let _home = zinc_home();
        let window = start();
        assert_eq!(synced(&window), style_of("zinc"));
        set_themes("light", "");
        assert_eq!(synced(&window), style_of("light"));
        set_themes("catppuccin-latte", "");
        assert_eq!(synced(&window), style_of("light"), "still light, no redraw");

        set_themes("light", "zinc");
        let session = Session::from_name(window.name());
        let ttl = crate::tmux::SIZE_OWNER_TTL;
        assert!(session.claim_size_owner("live-1", ttl));
        assert!(!session.claim_size_owner("tui-1-1", ttl), "only looks");
        session.release_size_owner("live-1");
        assert_eq!(synced(&window), style_of("zinc"), "held between two polls");
        let id = pane_field(window.name(), "#{window_id}");
        let decided = update(&id, style_of("zinc"), "live-1", Some(style_of("light")));
        assert!(session.steal_size_owner("tui-1-1"));
        tmux(&decided.unwrap());
        assert_eq!(window_style(&window), style_of("zinc"), "decided too early");
        assert_eq!(synced(&window), style_of("light"));
    }

    #[test]
    #[serial_test::serial]
    fn a_window_follows_the_theme_while_the_user_has_a_second_session_on_it() {
        require_tmux!();
        let _home = zinc_home();
        set_themes("light", "zinc");
        let window = start();
        assert!(Session::from_name(window.name()).steal_size_owner("live-1"));
        let personal = TmuxTestSession::from_name("theme_grouped");
        create_grouped_session(personal.name(), window.name());
        assert_eq!(synced(&window), style_of("zinc"));
        set_themes("zinc", "light");
        assert_eq!(synced(&window), style_of("light"));
    }

    /// aoe calls #60a060 light, tmux tells the agent dark.
    #[test]
    fn light_and_dark_are_as_tmux_tells_them() {
        let green = "bg=#60a060,fg=#000000";
        assert!(update("@1", green, "", Some(style_of("light"))).is_some());
        assert!(update("@1", green, "", Some(style_of("zinc"))).is_none());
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
    fn only_windows_that_are_aoes_alone_are_painted() {
        require_tmux!();
        let _home = zinc_home();
        let window = start();
        let personal = TmuxTestSession::from_name("theme_personal");
        tmux(&["new-session", "-d", "-s", personal.name(), "sleep 60"]);
        let link = format!("{}:7", window.name());
        tmux(&["link-window", "-d", "-s", personal.name(), "-t", &link]);
        // Another app dir's agent, whose title gives it the prefix of the terminals here.
        let prefix = crate::tmux::home_terminal::name_prefix().unwrap();
        let foreign = start_named(format!("{prefix}x_0badcafe"), SessionKind::Agent);
        assert_eq!(synced(&window), style_of("zinc"));
        assert_eq!(window_style(&personal), "default");
        assert_eq!(window_style(&foreign), "default");

        tmux(&[
            "link-window",
            "-d",
            "-s",
            window.name(),
            "-t",
            "theme_personal:7",
        ]);
        assert_eq!(
            synced(&window),
            "default",
            "the user's session shows it too"
        );
    }

    #[test]
    #[serial_test::serial]
    fn an_attached_terminal_is_not_painted() {
        require_tmux!();
        let _home = zinc_home();
        set_themes("light", "zinc");
        let window = start();
        let behind = format!("{}:1", window.name());
        tmux(&["new-window", "-d", "-t", &behind, "sleep 60"]);
        assert!(Session::from_name(window.name()).steal_size_owner("live-1"));
        assert_eq!(synced(&window), style_of("zinc"));
        assert_eq!(pane_field(&behind, "#{window-style}"), style_of("zinc"));
        let wait_attached = |want| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Session::from_name(window.name()).is_attached() != Some(want) {
                assert!(Instant::now() < deadline);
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
        assert_eq!(pane_field(&behind, "#{window-style}"), "default");
        drop(terminal.stdin.take());
        terminal.wait().unwrap();
        wait_attached(false);
        assert_eq!(synced(&window), style_of("zinc"), "still the Web's");
    }

    #[test]
    #[serial_test::serial]
    fn a_window_style_of_the_user_stays() {
        require_tmux!();
        let (home, _app_dir) = zinc_home();
        let conf = home.path().join(".tmux.conf");
        let turn_off = || std::fs::write(&conf, "set -g window-style default\n").unwrap();
        turn_off();
        let window = start();
        assert_eq!(synced(&window), "default");
        std::fs::remove_file(&conf).unwrap();
        assert_eq!(synced(&window), style_of("zinc"));
        turn_off();
        assert_eq!(synced(&window), "default", "turned off later");

        // A sourced file sets it after aoe painted the window.
        std::fs::remove_file(&conf).unwrap();
        assert_eq!(synced(&window), style_of("zinc"));
        tmux(&["set-option", "-gw", "window-style", "bg=red"]);
        let style = synced(&window);
        tmux(&["set-option", "-gwu", "window-style"]);
        assert_eq!(style, "bg=red");
    }
}
