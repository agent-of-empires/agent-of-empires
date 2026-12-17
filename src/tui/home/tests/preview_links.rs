//! A hyperlink in the preview keeps its OSC 8 target. A ratatui cell cannot carry one, so
//! each row's runs ride alongside the text at the place the frame put them; a plain click
//! there opens the target (#3735).

use super::*;
use crate::tui::home::PreviewTextView;
use ratatui::layout::Rect;

const AOE: &str = "https://example.com/aoe";

const PANE: Rect = Rect {
    x: 2,
    y: 3,
    width: 40,
    height: 4,
};

/// `text` as an OSC 8 run pointing at `uri`.
fn osc8(text: &str, uri: &str) -> String {
    format!("\x1b]8;;{uri}\x1b\\{text}\x1b]8;;\x1b\\")
}

/// Store `rows` as a capture and stage the preview text view the render path would have
/// set, so the click handler maps a screen cell onto a content line the same way.
fn stage(env: &mut TestEnv, rows: &[String]) {
    let content: String = rows.iter().map(|r| format!("{r}\n")).collect();
    env.view.preview_cache.store_capture(
        content,
        "s1".to_string(),
        "aoe_s1".to_string(),
        1,
        (PANE.width, PANE.height),
        None,
    );
    env.view.preview_cache.ensure_parsed();
    let total_lines = env
        .view
        .preview_cache
        .parsed_text
        .as_ref()
        .map_or(0, |t| t.lines.len());
    env.view.preview_area = PANE;
    env.view.preview_text_view = PreviewTextView {
        pane: PANE,
        first_line: 0,
        total_lines,
    };
}

#[test]
#[serial]
fn trash_reader_never_opens_links_from_previous_pane() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    stage(&mut env, &[osc8("old link", "https://example.com/old")]);
    assert_eq!(
        env.view.preview_link_at(PANE.x, PANE.y),
        Some("https://example.com/old".into())
    );
    env.view.mutate_instance(&id, |inst| {
        inst.trashed_at = Some(crate::time::Timestamp::now())
    });
    assert_eq!(env.view.preview_link_at(PANE.x, PANE.y), None);
}

#[test]
#[serial]
fn click_on_a_link_whose_text_hides_the_target_resolves_it() {
    let mut env = create_test_env_empty();
    stage(
        &mut env,
        &[format!("see {} now", osc8("the AoE repo", AOE))],
    );

    // Columns 4..16 of the row carry the link; `see ` and ` now` do not.
    for col in 4..16 {
        assert_eq!(
            env.view.preview_link_at(PANE.x + col, PANE.y),
            Some(AOE.to_string()),
            "column {col} is inside the link"
        );
    }
    for col in [0, 3, 16, 19] {
        assert_eq!(
            env.view.preview_link_at(PANE.x + col, PANE.y),
            None,
            "column {col} is outside the link"
        );
    }
}

#[test]
#[serial]
fn hovering_a_link_reveals_its_target_before_the_click() {
    // The click opens with no confirmation and the pane controls both the visible text and
    // the target, so hover is the user's only look at where a link goes.
    let mut env = create_test_env_empty();
    stage(
        &mut env,
        &[format!("see {} now", osc8("the AoE repo", AOE))],
    );

    assert_eq!(env.view.hovered_link(), None);
    assert!(env.view.update_hovered_link(PANE.x + 6, PANE.y), "changed");
    assert_eq!(
        env.view.hovered_link().as_deref(),
        Some("https://example.com/aoe")
    );

    // Resting on the same link reports no change, so the pointer moving within
    // it does not repaint every frame.
    assert!(!env.view.update_hovered_link(PANE.x + 7, PANE.y));

    // Leaving the link clears it rather than leaving a stale target up.
    assert!(env.view.update_hovered_link(PANE.x, PANE.y), "changed");
    assert_eq!(env.view.hovered_link(), None);
}

#[test]
#[serial]
fn a_repointed_label_re_collects_targets_for_unchanged_cells() {
    // The frame text carries each target, so a label repointed with no visible change still
    // changes the frame and re-collects its targets.
    let mut env = create_test_env_empty();
    let advertised = "see \x1b]8;;https://example.com/a\x1b\\the docs\x1b]8;;\x1b\\ now\n";
    env.view.preview_cache.store_capture(
        advertised.to_string(),
        "s1".to_string(),
        "aoe_s1".to_string(),
        1,
        (40, 4),
        None,
    );
    env.view.preview_cache.ensure_parsed();
    let painted = env.view.preview_cache.parsed_text.as_ref().unwrap();
    assert_eq!(painted.lines[0].to_string(), "see the docs now");
    let total_lines = painted.lines.len();
    env.view.preview_area = PANE;
    env.view.preview_text_view = PreviewTextView {
        pane: PANE,
        first_line: 0,
        total_lines,
    };
    assert_eq!(
        env.view.preview_link_at(PANE.x + 4, PANE.y).as_deref(),
        Some("https://example.com/a")
    );

    let restore = |env: &mut TestEnv, content: &str| {
        env.view.preview_cache.store_capture(
            content.to_string(),
            "s1".to_string(),
            "aoe_s1".to_string(),
            1,
            (40, 4),
            None,
        );
        env.view.preview_cache.ensure_parsed();
    };
    restore(
        &mut env,
        "see \x1b]8;;https://example.com/b\x1b\\the docs\x1b]8;;\x1b\\ now\n",
    );
    assert_eq!(
        env.view.preview_cache.parsed_text.as_ref().unwrap().lines[0].to_string(),
        "see the docs now",
        "the visible cells must be unchanged"
    );
    assert_eq!(
        env.view.preview_link_at(PANE.x + 4, PANE.y).as_deref(),
        Some("https://example.com/b"),
        "a repointed label must resolve to its new target"
    );

    // The pane reprints the label as plain text. Nothing is advertised any
    // more, so the label must stop being actionable.
    restore(&mut env, "see the docs now\n");
    assert_eq!(
        env.view.preview_link_at(PANE.x + 4, PANE.y),
        None,
        "an obsolete target must not survive the frame that dropped it"
    );
}

#[test]
#[serial]
fn a_non_web_target_stays_inert_until_a_prefix_allows_it() {
    // Extraction, the config reload, painting, the click hit-test and the hand-off
    // to the host terminal all follow `session.preview_link_prefixes`.
    use crate::session::config::update_config;
    use ratatui::style::Modifier;
    const VSCODE: &str = "vscode://file/Users/u/notes/a.md:12";
    let mut env = create_test_env_empty();
    let frame = format!(
        "see \x1b]8;;{VSCODE}\x1b\\notes/a.md\x1b]8;;\x1b\\ now\n\
         and \x1b]8;;javascript:alert(1)\x1b\\click me\x1b]8;;\x1b\\ too\n"
    );
    for (prefixes, live) in [
        (vec![], false),
        (vec!["vscode://file/".to_string()], true),
        (vec![], false),
    ] {
        update_config(|c| c.session.preview_link_prefixes = prefixes.clone()).unwrap();
        env.view.try_refresh_from_config_watcher().unwrap();
        env.view.preview_cache = crate::tui::home::PreviewCache::default();
        env.view.preview_cache.store_capture(
            frame.clone(),
            "s1".to_string(),
            "aoe_s1".to_string(),
            1,
            (40, 4),
            None,
        );
        env.view.preview_cache.ensure_parsed();
        let total_lines = env
            .view
            .preview_cache
            .parsed_text
            .as_ref()
            .unwrap()
            .lines
            .len();
        env.view.preview_area = PANE;
        env.view.preview_text_view = PreviewTextView {
            pane: PANE,
            first_line: 0,
            total_lines,
        };
        env.view.hyperlink_cells.lock().unwrap().clear();
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 60, 10));
        env.view.paint_preview_links(&mut buf);
        let underlined =
            |row: u16| (0..60).any(|col| buf[(col, row)].modifier.contains(Modifier::UNDERLINED));

        assert_eq!(underlined(PANE.y), live, "{prefixes:?}: underline");
        assert_eq!(
            env.view.preview_link_at(PANE.x + 4, PANE.y).as_deref(),
            live.then_some(VSCODE),
            "{prefixes:?}: click target"
        );
        assert_eq!(
            !env.view.hyperlink_cells.lock().unwrap().is_empty(),
            live,
            "{prefixes:?}: passed to the host terminal"
        );
        assert!(
            !underlined(PANE.y + 1),
            "{prefixes:?}: javascript underline"
        );
        assert_eq!(env.view.preview_link_at(PANE.x + 4, PANE.y + 1), None);
    }
}

#[cfg(unix)]
#[test]
fn every_opener_failure_ready_before_a_poll_is_reported() {
    use crate::tui::home::overlays::opener_failure_feedback;
    use std::os::unix::process::ExitStatusExt;
    let mut env = create_test_env_empty();
    for (url, code) in [("vscode://file/a", 1), ("vscode://file/b", 2)] {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(std::process::ExitStatus::from_raw(code << 8))
            .unwrap();
        env.view.opener_exits.push((url.to_string(), rx));
    }
    let failed = env.view.take_failed_openers();
    assert!(env.view.opener_exits.is_empty());
    let urls: Vec<&str> = failed.iter().map(|(url, _)| url.as_str()).collect();
    assert_eq!(urls, ["vscode://file/a", "vscode://file/b"]);
    assert_eq!(
        opener_failure_feedback(&failed),
        Some((
            "vscode://file/a\nvscode://file/b".to_string(),
            "nothing opened 2 links; copied vscode://file/a vscode://file/b".to_string()
        ))
    );
    let status = failed[0].1;
    assert_eq!(
        opener_failure_feedback(&failed[..1]),
        Some((
            "vscode://file/a".to_string(),
            format!("nothing opened it ({status}); copied vscode://file/a")
        ))
    );
    assert_eq!(opener_failure_feedback(&[]), None);
}

#[test]
#[serial]
fn the_link_policy_reloads_on_its_own() {
    // `refresh_link_policy` is what the main loop runs during live-send, when the
    // full config reload waits.
    use crate::session::config::update_config;
    let mut env = create_test_env_empty();
    update_config(|c| c.session.preview_link_prefixes = vec!["vscode://file/".to_string()])
        .unwrap();
    assert!(env.view.refresh_link_policy());
    assert_eq!(env.view.preview_link_prefixes, ["vscode://file/"]);
    assert!(crate::session::preview_link_openable("vscode://file/x"));
    assert!(!env.view.refresh_link_policy(), "unchanged");
    update_config(|c| c.session.preview_link_prefixes = Vec::new()).unwrap();
    assert!(env.view.refresh_link_policy());
    assert!(env.view.preview_link_prefixes.is_empty());
    assert!(!crate::session::preview_link_openable("vscode://file/x"));
}
