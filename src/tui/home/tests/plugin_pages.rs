//! The rows of plugin pages with a terminal view.

use super::pane_focus::{held_text, pane_running};
use super::plugin_commands::open_palette_and_pick;
use super::suggested_group::recorded_opens;
use super::*;
use crate::session::config::GroupByMode;
use crate::session::{Item, LegacyToolObservation};
use crate::tmux::test_helpers::{require_tmux, TmuxTestSession};
use crate::tui::home::plugin_pages::{PageIntent, PageKey, PageOpened, PendingPluginPage};
use crate::tui::session_feed::{NativeLease, NativePreparation, PreparedTerminal};

/// One session below two rows: Desks, with a count, and a plugin that needs approval.
fn env_with_rows() -> TestEnv {
    let mut env = create_test_env_with_sessions(1);
    env.view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [{ "plugin_id": "acme.desks", "slot": "page", "id": "desks",
                      "payload": { "aoe": { "count": 120 } } }],
        "notifications": [],
        "terminal_pages": [
            { "plugin_id": "acme.desks", "id": "desks", "title": "Desks", "state": "ready" },
            { "plugin_id": "acme.board", "id": "board", "title": "Board", "state": "needs_approval" }
        ]
    }))
    .unwrap();
    env
}

#[test]
#[serial]
fn rows_lead_the_list_and_leave_the_cursor_on_the_session() {
    let mut env = env_with_rows();
    let session = env.view.selected_session.clone();
    assert!(session.is_some());
    env.view.refresh_projection_presentation();
    assert_eq!(env.view.selected_session, session);
    let screen = render_home_to_string(&mut env.view, 160, 14);
    let rows: Vec<&str> = screen.lines().filter(|line| line.contains('⊞')).collect();
    assert!(
        rows[0].contains("Board") && rows[0].contains("needs approval"),
        "{screen}"
    );
    assert!(
        rows[1].contains("Desks") && rows[1].contains("99+"),
        "{screen}"
    );

    // At startup the rows can come before the first session does.
    env.view.flat_items = env.view.plugin_page_rows();
    env.view.cursor = 0;
    env.view.update_selected();
    env.view.refresh_projection_presentation();
    assert_eq!(env.view.selected_session, session);
}

pub(super) fn offer_home_terminal(view: &mut HomeView) {
    let pages = &mut view.plugin_ui.snapshot.terminal_pages;
    pages.push(crate::plugin::ui_state::TerminalPage::home_terminal(None));
}

fn lists_home_terminal(view: &HomeView) -> bool {
    matches!(view.flat_items.last(), Some(Item::PluginPage { page, .. }) if page.is_home_terminal())
}

fn select_row(env: &mut TestEnv, title: &str) {
    let is_row = |item: &Item| matches!(item, Item::PluginPage { page, .. } if page.title == title);
    env.view.cursor = env.view.flat_items.iter().position(is_row).unwrap();
    env.view.update_selected();
}

#[test]
#[serial]
fn a_row_opens_in_the_browser_or_leads_to_the_approval() {
    let mut env = env_with_rows();
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    env.view
        .set_sidebar_source(crate::tui::session_feed::SidebarSource::Daemon, None);
    env.view.serve_running = true;
    env.view.serve_url = Some("http://127.0.0.1:8080/?token=secret".to_owned());
    env.view.refresh_projection_presentation();
    select_row(&mut env, "Desks");
    let opened = recorded_opens(|| env.view.open_plugin_page_in_browser());
    let url = "http://127.0.0.1:8080/plugins/acme.desks/desks?token=secret";
    assert_eq!(opened, [url]);
    // A search result of a page without a terminal view.
    let page = crate::tui::dialogs::SearchPage {
        plugin_id: "acme.notes".into(),
        id: "notes".into(),
        title: "Notes".into(),
        worker: None,
    };
    let opened = recorded_opens(|| env.view.open_page_link(&page, "n.1"));
    let url = "http://127.0.0.1:8080/plugins/acme.notes/notes?token=secret&link=n.1";
    assert_eq!(opened, [url]);
    select_row(&mut env, "Board");
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.plugin_manager_dialog.is_some());
}

fn running_program() -> TmuxTestSession {
    let pane = TmuxTestSession::new("plugin_page");
    let session = crate::tmux::Session::from_name(pane.name());
    session.create("/tmp", Some("cat"), "default").unwrap();
    pane
}

/// The palette lists its row until the selection leaves it, and opening it types into the shell
/// the Daemon answers with.
#[tokio::test]
#[serial]
async fn the_palette_opens_the_home_terminal_whose_row_is_hidden() {
    require_tmux!();
    let pane = running_program();
    let answer = serde_json::json!({
        "tmux_session": pane.name(), "status": "created",
        "input_pane": crate::tmux::utils::input_pane(pane.name()),
    });
    let open = axum::routing::post(|| async move { axum::Json(answer) });
    let app = axum::Router::new().route("/api/home-terminal", open);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut env = env_with_rows();
    let client = crate::daemon::DaemonClient::new(&url, None).unwrap();
    env.view.session_feed.connect_for_test(client);
    offer_home_terminal(&mut env.view);
    env.view.refresh_projection_presentation();
    assert!(!lists_home_terminal(&env.view), "hidden by default");

    // The first session arrives while the shell opens, then while it takes keys.
    let first_session_arrives = |view: &mut HomeView| {
        view.flat_items = view.plugin_page_rows();
        view.flat_items.extend(view.home_terminal_row());
        view.cursor = view.flat_items.len() - 1;
        let rows = view.flat_items.len();
        view.refresh_projection_presentation();
        assert!(view.flat_items.len() > rows);
        assert_eq!(view.cursor, view.flat_items.len() - 1);
        assert!(lists_home_terminal(view));
    };
    env.view.open_home_terminal();
    first_session_arrives(&mut env.view);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while env.view.take_plugin_page().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    first_session_arrives(&mut env.view);
    let live = env.view.live_send.as_ref().unwrap();
    assert_eq!((&live.session_id, &*live.tmux_name), (&None, pane.name()));
    server.abort();

    let exit = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
    env.view.handle_key(exit, None);
    assert!(lists_home_terminal(&env.view), "selected");
    env.view.handle_key(key(KeyCode::Up), None);
    assert!(!lists_home_terminal(&env.view));
    assert!(env.view.home_terminal().is_some());
}

/// It is the last row, so the headers of another grouping move it.
#[test]
#[serial]
fn a_selected_terminal_row_stays_selected_and_live() {
    require_tmux!();
    let mut env = create_test_env_with_sessions(2);
    offer_home_terminal(&mut env.view);
    env.view.show_terminal_row = true;
    env.view.rebuild_flat_items();
    let pane = running_program();
    open_row(&mut env, "Terminal", PageIntent::Live, &pane);
    assert!(env.view.take_plugin_page().is_some());

    env.view.show_terminal_row = false;
    env.view.rebuild_flat_items_keeping_cursor();
    let rows = env.view.flat_items.len();
    let sort = env.view.sort_order;
    env.view.show_sidebar_view(GroupByMode::Project, sort);
    assert!(env.view.flat_items.len() > rows);
    let page = env.view.plugin_page_at_cursor();
    assert!(page.is_some_and(|page| page.is_home_terminal()));
    assert!(env.view.live_send.is_some());
}

#[test]
#[serial]
fn the_palette_finds_the_home_terminal_before_the_paired_one() {
    for query in ["term", "terminal", "computer", "home"] {
        let mut env = create_test_env_with_sessions(1);
        offer_home_terminal(&mut env.view);
        open_palette_and_pick(&mut env, query);
        assert!(lists_home_terminal(&env.view), "{query}");
    }
}

/// Enter on Desks, with the Daemon's answer already there.
fn open_desks(env: &mut TestEnv, pane: &TmuxTestSession) {
    open_row(env, "Desks", PageIntent::Live, pane);
}

fn open_row(env: &mut TestEnv, title: &str, intent: PageIntent, pane: &TmuxTestSession) {
    open_row_with(env, title, intent, prepared(pane));
}

fn prepared(pane: &TmuxTestSession) -> PreparedTerminal {
    PreparedTerminal {
        tmux_name: pane.name().to_owned(),
        recovery: None,
        input_pane: crate::plugin::page_terminal::input_pane(pane.name()),
        link_refused: false,
    }
}

fn open_row_with(env: &mut TestEnv, title: &str, intent: PageIntent, view: PreparedTerminal) {
    select_row(env, title);
    let (answer, result) = tokio::sync::oneshot::channel();
    assert!(answer.send(Ok(view)).is_ok());
    env.view.pending_plugin_page = Some(PendingPluginPage {
        key: PageKey::of(env.view.plugin_page_at_cursor().unwrap()),
        title: title.into(),
        intent,
        only_if_running: false,
        preparation: NativePreparation {
            lease: NativeLease::valid_for_test(),
            result,
        },
    });
}

#[test]
#[serial]
fn a_click_into_the_view_keeps_the_message_that_its_plugin_did_not_take_the_link() {
    require_tmux!();
    let pane = running_program();
    for intent in [PageIntent::Live, PageIntent::Focus] {
        let mut env = env_with_rows();
        env.view.refresh_projection_presentation();
        let view = PreparedTerminal {
            link_refused: true,
            ..prepared(&pane)
        };
        open_row_with(&mut env, "Desks", intent, view);
        assert!(env.view.take_plugin_page().is_some());
        let said = env.view.info_dialog.as_ref().map(|dialog| dialog.title());
        assert_eq!(said, Some("Result not confirmed"));
    }
}

/// A key can come right after the news, so no tick may be needed.
#[test]
#[serial]
fn the_palette_hears_of_a_new_worker_with_the_news_of_it() {
    let mut env = create_test_env_with_sessions(1);
    let open = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
    env.view.handle_key(open, None);
    for worker in ["1", "2"] {
        env.view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
            "entries": [],
            "notifications": [],
            "pages": [{ "plugin_id": "acme.notes", "id": "notes", "title": "Notes",
                        "search": true, "search_worker": worker }]
        }))
        .unwrap();
        assert!(env.view.apply_plugin_ui_updates());
        let palette = env.view.command_palette.as_ref().unwrap();
        assert_eq!(palette.search_pages()[0].worker.as_deref(), Some(worker));
    }
}

#[test]
#[serial]
fn a_shell_that_ended_at_once_leaves_a_row_that_says_how_to_start_it() {
    let mut env = env_with_rows();
    offer_home_terminal(&mut env.view);
    env.view.show_terminal_row = true;
    env.view.refresh_projection_presentation();
    let never_started = TmuxTestSession::new("plugin_page");
    open_row(&mut env, "Terminal", PageIntent::Live, &never_started);
    assert!(env.view.take_plugin_page().is_some());
    assert!(env.view.info_dialog.is_some());
    let page = env.view.plugin_page_at_cursor().unwrap();
    let hint = env.view.plugin_view_hint(page);
    assert!(hint.starts_with("Not running."), "{hint}");
}

/// The shell can end after the Daemon's answer, and another Client start the next one, which has
/// the same tmux name.
#[test]
#[serial]
fn tab_hands_the_terminal_only_to_the_shell_that_was_opened() {
    require_tmux!();
    let mut env = env_with_rows();
    offer_home_terminal(&mut env.view);
    env.view.show_terminal_row = true;
    env.view.refresh_projection_presentation();
    let pane = running_program();
    open_row(&mut env, "Terminal", PageIntent::Attach, &pane);
    let Some(PageOpened::Attach {
        tmux_name,
        input_pane,
        lease,
    }) = env.view.take_plugin_page()
    else {
        panic!("Tab did not attach");
    };

    let shell = crate::tmux::Session::from_name(&tmux_name);
    shell.kill().unwrap();
    crate::tmux::test_helpers::settle_server();
    shell.create("/tmp", Some("cat"), "default").unwrap();
    let resize = ["resize-window", "-x", "90", "-y", "20", "-t", &tmux_name];
    let resized = crate::tmux::tmux_command().args(resize).status().unwrap();
    assert!(resized.success());
    let error =
        crate::tui::app::hand_over(&tmux_name, input_pane.as_ref(), &lease, false).unwrap_err();
    assert!(error.to_string().contains("started again"), "{error:#}");
    let sizing = crate::tmux::test_helpers::pane_field(&tmux_name, "#{window-size}");
    assert_eq!(sizing, "manual", "the next shell's size was touched");
}

/// Puts a `tmux` first on `PATH` that handles the commands `arms` match, and runs the others.
#[cfg(unix)]
fn tmux_with(arms: &str) -> (tempfile::TempDir, crate::session::test_support::EnvGuard) {
    let bin = tempfile::tempdir().unwrap();
    let tmux = bin.path().join("tmux");
    let script = format!(
        "#!/bin/sh\nbin=${{0%/*}}\ncase \" $* \" in {arms} esac\nPATH=${{PATH#*:}}\nexec tmux \"$@\"\n"
    );
    std::fs::write(&tmux, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&tmux, mode).unwrap();
    let path = std::env::var("PATH").unwrap();
    let path = format!("{}:{path}", bin.path().display());
    let guard = crate::session::test_support::EnvGuard::set(&[("PATH", path)]);
    (bin, guard)
}

/// Each change happens while tmux handles the sizing, after the first check.
#[cfg(unix)]
#[test]
#[serial]
fn tab_attaches_nothing_when_the_permission_or_the_program_goes_meanwhile() {
    require_tmux!();
    let _app_dir = crate::session::test_support::isolate_app_dir();
    for (revoke, refusal) in [(true, "permission revoked"), (false, "started again")] {
        let pane = TmuxTestSession::new(&format!("{}meanwhile", crate::tmux::PAGE_PREFIX));
        let session = crate::tmux::Session::from_name(pane.name());
        session.create("/tmp", Some("cat"), "default").unwrap();
        let opened = crate::tmux::utils::input_pane(pane.name()).unwrap();
        let (bin, _path) = tmux_with(
            r#"*' window-size latest '*) echo > "$bin/sizing"; read -r _ < "$bin/changed";;
            *' attach-session '*|*' switch-client '*) : > "$bin/attached"; exit 1;;"#,
        );
        let [sizing, changed] = ["sizing", "changed"].map(|name| bin.path().join(name));
        for pipe in [&sizing, &changed] {
            nix::unistd::mkfifo(pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        }
        let lease = NativeLease::valid_for_test();
        let (held, name) = (lease.clone(), pane.name().to_owned());
        // Not joined, so that a handoff without the sizing fails instead of hanging.
        std::thread::spawn(move || {
            std::fs::read(sizing).unwrap();
            if revoke {
                held.cancel_continuation();
            } else {
                let respawn = ["respawn-pane", "-k", "-t", &name, "cat"];
                let status = crate::tmux::tmux_command().args(respawn).status();
                assert!(status.unwrap().success());
            }
            std::fs::write(changed, "\n").unwrap();
        });
        let error =
            crate::tui::app::hand_over(pane.name(), Some(&opened), &lease, false).unwrap_err();
        assert!(!bin.path().join("attached").exists(), "{refusal}");
        assert!(error.to_string().contains(refusal), "{error:#}");
    }
}

/// Only the home terminal needs tmux to confirm its pane; another program refuses both.
#[cfg(unix)]
#[test]
#[serial]
fn tab_opens_a_plugin_page_when_tmux_cannot_tell_its_pane() {
    require_tmux!();
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let prefixes = [crate::tmux::PAGE_PREFIX, crate::tmux::HOME_TERMINAL_PREFIX];
    let [page, shell] = prefixes.map(|prefix| {
        let pane = TmuxTestSession::new(&format!("{prefix}attach"));
        let session = crate::tmux::Session::from_name(pane.name());
        session.create("/tmp", Some("cat"), "default").unwrap();
        let resize = ["resize-window", "-x", "90", "-y", "20", "-t", pane.name()];
        let resized = crate::tmux::tmux_command().args(resize).status().unwrap();
        assert!(resized.success());
        let opened = crate::tmux::utils::input_pane(pane.name()).unwrap();
        (pane, opened)
    });
    // The window's sizing changes only once the check has passed.
    let sizing_after = |pane: &TmuxTestSession, opened: &LegacyToolObservation| {
        let lease = NativeLease::valid_for_test();
        crate::tui::app::hand_over(pane.name(), Some(opened), &lease, false).unwrap_err();
        crate::tmux::test_helpers::pane_field(pane.name(), "#{window-size}")
    };
    assert_eq!(sizing_after(&page.0, &pane_running(1)), "manual");

    let _tmux = tmux_with("*' list-panes '*|*' attach-session '*|*' switch-client '*) exit 1;;");
    assert_eq!(sizing_after(&page.0, &page.1), "latest");
    assert_eq!(sizing_after(&shell.0, &shell.1), "manual");
}

#[test]
#[serial]
fn a_page_takes_keys_only_while_its_row_is_selected() {
    require_tmux!();
    let mut env = env_with_rows();
    env.view.refresh_projection_presentation();
    let pane = running_program();

    open_desks(&mut env, &pane);
    select_row(&mut env, "Board");
    assert!(env.view.take_plugin_page().is_none());
    assert!(env.view.live_send.is_none(), "a late answer took the keys");

    open_desks(&mut env, &pane);
    assert!(env.view.leave_live_on_click_away(0, 0));
    assert!(env.view.take_plugin_page().is_none());

    for leave in ["selection", "click on its row", "plugin"] {
        open_desks(&mut env, &pane);
        assert!(matches!(
            env.view.take_plugin_page(),
            Some(PageOpened::Redraw)
        ));
        let live = env.view.live_send.as_ref().unwrap();
        assert_eq!((&live.session_id, &*live.tmux_name), (&None, pane.name()));
        env.view.refresh_projection_presentation();
        assert!(env.view.live_send.is_some(), "a refresh ended live mode");
        match leave {
            "selection" => select_row(&mut env, "Board"),
            "plugin" => {
                env.view.plugin_ui.snapshot.terminal_pages.clear();
                env.view.refresh_projection_presentation();
            }
            _ => {
                render_geometry(&mut env.view);
                let area = env.view.list_inner_area;
                env.view
                    .handle_click(area.x, area.y + env.view.cursor as u16);
                assert!(env.view.info_dialog.is_none(), "the click opened it again");
            }
        }
        assert!(env.view.live_send.is_none(), "{leave}");
    }
    // The row is gone, so the session that took its place is selected.
    assert!(env.view.selected_session.is_some());
}

/// Without a question, Restart must not end a program that runs by now, and a click must not start
/// one that ended.
#[tokio::test]
#[serial]
async fn restart_and_a_click_ask_for_no_more_than_they_may() {
    use crate::daemon::{DaemonClient, PluginPageTerminalBody};
    let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let open = axum::routing::post(
        |axum::Json(body): axum::Json<PluginPageTerminalBody>| async move {
            let request = (body.restart, body.only_if_running, body.link);
            sent.send(request).unwrap();
        },
    );
    let app = axum::Router::new().route("/api/plugins/{id}/pages/{page}/terminal", open);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut env = env_with_rows();
    let client = DaemonClient::new(&url, None).unwrap();
    env.view.session_feed.connect_for_test(client);
    env.view.refresh_projection_presentation();
    select_row(&mut env, "Desks");
    env.view.restart_plugin_view();
    assert!(env.view.confirm_dialog.is_none());
    let wait = std::time::Duration::from_secs(10);
    let restart = tokio::time::timeout(wait, requests.recv()).await;
    assert_eq!(restart.unwrap(), Some((false, false, None)));

    env.view.cancel_native_attachment();
    assert!(env.view.activate_plugin_page(PageIntent::Focus));
    let click = tokio::time::timeout(wait, requests.recv()).await;
    assert_eq!(click.unwrap(), Some((false, true, None)));

    // Opening the row while the click's answer is out waits for it, then may start the program.
    assert!(env.view.activate_plugin_page(PageIntent::Live));
    let opened = tokio::time::timeout(wait, async {
        loop {
            env.view.take_plugin_page();
            if let Ok(request) = requests.try_recv() {
                break request;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });
    assert_eq!(opened.await.unwrap(), (false, false, None));

    // A search result of the same page asks again, with where to go.
    let page = crate::tui::dialogs::SearchPage {
        plugin_id: "acme.desks".into(),
        id: "desks".into(),
        title: "Desks".into(),
        worker: None,
    };
    env.view.open_page_link(&page, "a.1");
    let linked = tokio::time::timeout(wait, requests.recv()).await;
    assert_eq!(linked.unwrap(), Some((false, false, Some("a.1".into()))));
    server.abort();
}

/// An opening may start the program again after a click was refused; what was typed for the old
/// one must not reach the new one.
#[tokio::test]
#[serial]
async fn what_was_typed_after_a_click_reaches_only_the_program_that_ran_then() {
    require_tmux!();
    let pane = running_program();
    let running = crate::plugin::page_terminal::input_pane(pane.name()).unwrap();
    let cases = [
        ("refused", None, ""),
        ("another program", Some(pane_running(1)), ""),
        ("the same program", Some(running.clone()), "qz"),
    ];
    for (name, first, typed) in cases {
        let mut env = env_with_rows();
        // Nothing listens there; the test answers instead.
        let client = crate::daemon::DaemonClient::new("http://127.0.0.1:1", None).unwrap();
        env.view.session_feed.connect_for_test(client);
        env.view.refresh_projection_presentation();
        select_row(&mut env, "Desks");
        let view = &mut env.view;
        let answer = |view: &mut HomeView, input_pane: Option<LegacyToolObservation>| {
            let (answer, result) = tokio::sync::oneshot::channel();
            let opened = input_pane.map(|input_pane| PreparedTerminal {
                tmux_name: pane.name().to_owned(),
                recovery: None,
                input_pane: Some(input_pane),
                link_refused: false,
            });
            assert!(answer.send(opened.ok_or("ended".to_owned())).is_ok());
            view.pending_plugin_page
                .as_mut()
                .unwrap()
                .preparation
                .result = result;
            assert!(view.take_plugin_page().is_some());
        };

        assert!(view.activate_plugin_page(PageIntent::Focus), "{name}");
        view.held_input = Some(Default::default());
        assert!(view.hold_key(key(KeyCode::Char('q'))), "{name}");
        assert!(view.activate_plugin_page(PageIntent::Live), "{name}");
        answer(view, first);
        assert!(view.info_dialog.is_none(), "{name}");
        assert!(view.hold_key(key(KeyCode::Char('z'))), "{name}");
        answer(view, Some(running.clone()));
        assert!(view.live_send.is_some(), "{name}");
        assert_eq!(held_text(view), typed, "{name}");
    }
}

#[tokio::test]
#[serial]
async fn runtime_confirmation_waits_for_a_clicked_page_and_its_held_input() {
    use crate::daemon::SessionMutation;
    use crossterm::event::{MouseButton, MouseEventKind};
    require_tmux!();
    for title in ["Desks", "Terminal"] {
        let pane = running_program();
        let mut env = env_with_rows();
        offer_home_terminal(&mut env.view);
        env.view.show_terminal_row = true;
        let page = env
            .view
            .plugin_ui
            .snapshot
            .terminal_pages
            .iter_mut()
            .find(|page| page.title == title)
            .unwrap();
        page.state = crate::plugin::ui_state::TerminalPageState::Ready;
        page.tmux_session = Some(pane.name().to_owned());
        let input_pane =
            crate::tmux::utils::input_pane(pane.name()).expect("fixture running pane identity");
        let response = serde_json::json!({
            "tmux_session": pane.name(), "status": "created",
            "input_pane": input_pane,
            "link_refused": false,
        });
        let (seen, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let open = {
            let gate = gate.clone();
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let (seen, gate, response) = (seen.clone(), gate.clone(), response.clone());
                async move {
                    seen.send(body).unwrap();
                    gate.notified().await;
                    axum::Json(response)
                }
            })
        };
        let router = axum::Router::new()
            .route("/api/home-terminal", open.clone())
            .route("/api/plugins/acme.desks/pages/desks/terminal", open);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let owner = env.view.instance_at(0).id.clone();
        let mut driver = env.view.session_feed.capture_request_driver_for_test();
        env.view
            .session_feed
            .connect_for_test(crate::daemon::DaemonClient::new(&url, None).unwrap());
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &owner, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        env.view.refresh_projection_presentation();
        select_row(&mut env, title);
        render_home_to_string(&mut env.view, 120, 40);
        let view = &mut env.view;
        assert_eq!(view.plugin_page_at_cursor().unwrap().title, title);
        let area = view.preview_pane_area;
        assert!(area.width > 0 && area.height > 0);
        let (col, row) = (area.x + area.width / 2, area.y + area.height / 2);
        assert!(
            view.track_pane_press(
                MouseEventKind::Down(MouseButton::Left),
                KeyModifiers::NONE,
                col,
                row
            ),
            "{title}"
        );
        view.session_feed
            .submit(owner.clone(), SessionMutation::Stop)
            .unwrap();
        let lost = driver().unwrap();
        assert_eq!(lost.id, owner);
        drop(lost);
        view.apply_session_feed_before_input();
        assert!(view.confirm_dialog.is_none());
        assert!(view.focus_pressed_pane(col, row));
        assert!(view.hold_key(key(KeyCode::Char('q'))));
        assert!(view.hold_paste("paste"));
        let wait = std::time::Duration::from_secs(10);
        let request = tokio::time::timeout(wait, requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request["only_if_running"], true);
        view.apply_session_feed();
        assert!(view.confirm_dialog.is_none());
        assert!(view.take_plugin_page().is_none());
        assert!(view.pending_plugin_page.is_some());
        gate.notify_one();
        tokio::time::timeout(wait, async {
            loop {
                // App promotes feed before taking a ready page receipt.
                view.apply_session_feed();
                assert!(view.confirm_dialog.is_none());
                if view.take_plugin_page().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(view.live_send.is_some());
        assert_eq!(held_text(view), "qpaste");
        view.apply_session_feed();
        assert_eq!(
            view.pending_indeterminate_resolution.as_deref(),
            Some(owner.as_str())
        );
        assert!(!view.session_feed.can_submit(&owner));
        server.abort();
    }
}

#[test]
#[serial]
fn a_pages_takeover_shows_on_its_row_and_its_dead_program_ends_live_mode() {
    require_tmux!();
    let mut env = env_with_rows();
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    env.view.refresh_projection_presentation();
    let pane = running_program();

    open_desks(&mut env, &pane);
    env.view.take_plugin_page();
    let worker = env.view.live_send_worker.as_ref().unwrap();
    worker.force_lock_lost_for_test();
    assert!(env.view.poll_live_send_takeover());
    for (row, shown) in [("Desks", true), ("Board", false)] {
        select_row(&mut env, row);
        let screen = render_home_to_string(&mut env.view, 120, 24);
        assert_eq!(screen.contains("took control"), shown, "{row}:\n{screen}");
    }

    open_desks(&mut env, &pane);
    env.view.take_plugin_page();
    assert!(env.view.live_send.is_some());
    // Without another session the tmux server goes too, and the key path can't confirm the loss.
    let _other = running_program();
    drop(pane);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while env.view.live_send.is_some() {
        assert!(std::time::Instant::now() < deadline, "keys go nowhere");
        env.view.handle_key(key(KeyCode::Char('x')), None);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(env.view.info_dialog.is_some());
}

#[test]
#[serial]
fn a_selected_pages_pane_gets_the_previews_size() {
    require_tmux!();
    let name = format!("{}size_{}", crate::tmux::PAGE_PREFIX, std::process::id());
    let pane = TmuxTestSession::from_name(name.clone());
    crate::tmux::Session::from_name(pane.name())
        .create_with_size("/tmp", Some("cat"), Some((160, 60)), "default")
        .unwrap();
    let mut env = env_with_rows();
    env.view.plugin_ui.snapshot.terminal_pages[0].tmux_session = Some(name.clone());
    env.view.refresh_projection_presentation();
    select_row(&mut env, "Desks");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        render_home_to_string(&mut env.view, 100, 24);
        let area = env.view.preview_pane_area;
        let size = crate::tmux::test_helpers::pane_field(&name, "#{pane_width}x#{pane_height}");
        if size == format!("{}x{}", area.width, area.height) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{size}, not {area}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
#[serial]
fn a_click_only_selects_an_unapproved_row_and_a_double_click_or_tab_opens_it() {
    let mut env = env_with_rows();
    let session = env.view.selected_session.clone().unwrap();
    env.view.refresh_projection_presentation();
    env.view.live_send = Some(live_send_state(&session, "live", "aoe_test_plugin_row"));
    render_geometry(&mut env.view);
    let now = std::time::Instant::now();

    assert_eq!(env.view.handle_click_at(now, 5, 1), None);
    assert!(env.view.plugin_page_at_cursor().is_some());
    assert!(env.view.live_send.is_none());
    assert!(env.view.plugin_manager_dialog.is_none());

    render_geometry(&mut env.view);
    assert_eq!(env.view.handle_click_at(now, 5, 1), None);
    assert!(env.view.plugin_manager_dialog.take().is_some());

    env.view.handle_key(key(KeyCode::Tab), None);
    assert!(env.view.plugin_manager_dialog.is_some());
}

#[test]
#[serial]
fn a_rows_menu_ends_live_mode_and_goes_when_the_row_does() {
    let mut env = env_with_rows();
    let session = env.view.selected_session.clone().unwrap();
    env.view.refresh_projection_presentation();
    env.view.live_send = Some(live_send_state(&session, "live", "aoe_test_live"));
    render_geometry(&mut env.view);
    assert!(env.view.handle_right_click(5, 1));
    assert!(env.view.context_menu.is_some());
    assert!(env.view.live_send.is_none());
    // Board is gone; its index now holds Desks.
    env.view.plugin_ui.snapshot.terminal_pages.pop();
    env.view.refresh_projection_presentation();
    assert!(env.view.context_menu.is_none());

    // So does the last row; the menu of the empty list then stays.
    env.view.instances.clear();
    env.view.refresh_projection_presentation();
    render_geometry(&mut env.view);
    assert!(env.view.handle_right_click(5, 1));
    env.view.plugin_ui.snapshot.terminal_pages.clear();
    env.view.refresh_projection_presentation();
    assert!(env.view.flat_items.is_empty() && env.view.context_menu.is_none());
    render_geometry(&mut env.view);
    assert!(env.view.handle_right_click(5, 1));
    env.view.refresh_projection_presentation();
    assert!(env.view.context_menu.is_some());
}

#[test]
#[serial]
fn a_list_of_plugin_rows_alone_keeps_the_cursor_on_its_page() {
    let mut env = env_with_rows();
    env.view.instances.clear();
    env.view.refresh_projection_presentation();
    assert_eq!(env.view.flat_items.len(), 2);
    let screen = render_home_to_string(&mut env.view, 160, 14);
    assert!(
        screen.contains("Desks") && screen.contains("No sessions yet"),
        "{screen}"
    );
    env.view.cursor = 1;
    env.view.update_selected();
    // Board, above Desks, goes; Zoo, below it, must not get the cursor.
    let pages = &mut env.view.plugin_ui.snapshot.terminal_pages;
    pages[1].id = "zoo".into();
    pages[1].title = "Zoo".into();
    env.view.refresh_projection_presentation();
    assert_eq!(env.view.plugin_page_at_cursor().unwrap().title, "Desks");
}

#[test]
#[serial]
fn a_double_click_is_two_clicks_on_the_same_page() {
    let mut env = env_with_rows();
    let agenda = &mut env.view.plugin_ui.snapshot.terminal_pages[0];
    agenda.title = "Agenda".into();
    agenda.state = crate::plugin::ui_state::TerminalPageState::NeedsApproval;
    env.view.refresh_projection_presentation();
    let now = std::time::Instant::now();
    render_geometry(&mut env.view);
    env.view.handle_click_at(now, 5, 1);
    assert_eq!(env.view.plugin_page_at_cursor().unwrap().title, "Agenda");
    // Agenda goes, so Board takes its place.
    env.view.plugin_ui.snapshot.terminal_pages.remove(0);
    env.view.refresh_projection_presentation();
    render_geometry(&mut env.view);
    env.view.handle_click_at(now, 5, 1);
    assert!(env.view.plugin_manager_dialog.is_none());
    render_geometry(&mut env.view);
    env.view.handle_click_at(now, 5, 1);
    assert!(env.view.plugin_manager_dialog.is_some());
}
