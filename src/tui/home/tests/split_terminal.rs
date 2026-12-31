//! Split preview: the agent above its paired terminal, `view_mode` picking the focused
//! half and the other half painted from its own observer-only capture.

use super::*;

/// One selected session with split preview and a daemon-observed paired terminal.
pub(super) fn split_env(structured: bool, running: bool) -> (TestEnv, String, String) {
    let mut inst = Instance::new("splitter", "/tmp/split");
    if structured {
        inst.runtime = crate::session::View::Structured;
    }
    let agent = crate::tmux::Session::generate_name(&inst.id, &inst.title);
    let term = crate::tmux::TerminalSession::generate_name(&inst.id, &inst.title);
    let mut env = seeded_env(test_home(), &[inst.clone()], true);
    env.view.mutate_instance(&inst.id, |instance| {
        instance.auxiliary = vec![crate::session::AuxiliaryObservation {
            target: crate::session::AuxiliaryTarget::Host { index: 0 },
            pane: crate::session::PaneObservation {
                state: if running {
                    crate::session::PanePresence::Alive
                } else {
                    crate::session::PanePresence::Absent
                },
                tmux_session: running.then(|| term.clone()),
                legacy_tool: None,
            },
        }];
    });
    env.view.select_session_by_id(&inst.id);
    env.view.split_terminal = true;
    (env, agent, term)
}

#[test]
#[serial]
fn split_preview_layout_and_focus() {
    let cache = crate::tmux::SessionCacheGuard::capture();
    struct Case {
        name: &'static str,
        structured: bool,
        mode: ViewMode,
        agent_alive: bool,
        running: bool,
        height: u16,
        expect_split: bool,
    }
    let base = |name| Case {
        name,
        structured: false,
        mode: ViewMode::Structured,
        agent_alive: true,
        running: true,
        height: 40,
        expect_split: true,
    };
    let cases = [
        base("agent focused"),
        Case {
            mode: ViewMode::Terminal,
            ..base("terminal focused")
        },
        Case {
            running: false,
            ..base("no terminal yet")
        },
        Case {
            structured: true,
            expect_split: false,
            ..base("structured session stays single")
        },
        Case {
            height: 14,
            expect_split: false,
            ..base("short preview stays single")
        },
        Case {
            mode: ViewMode::Terminal,
            agent_alive: false,
            expect_split: false,
            ..base("gone agent stays single")
        },
    ];
    for case in cases {
        let Case {
            name,
            structured,
            mode,
            agent_alive,
            running,
            height,
            expect_split,
        } = case;
        let (mut env, agent, _term) = split_env(structured, running);
        let present: &[&str] = if agent_alive { &[agent.as_str()] } else { &[] };
        cache.force_present(present);
        env.view.view_mode = mode.clone();

        let screen = render_home_to_string(&mut env.view, 120, height);

        assert_eq!(
            screen.contains(" Terminal ─"),
            expect_split,
            "{name}:\n{screen}"
        );
        if !expect_split {
            assert!(env.view.split_capture_worker.is_none(), "{name}");
            continue;
        }
        let outer = env.view.preview_outer_area;
        let midpoint = outer.y + outer.height / 2;
        let preview = env.view.preview_area;
        match mode {
            ViewMode::Terminal => assert!(preview.y > midpoint, "{name}: {preview:?}"),
            _ => assert!(preview.bottom() <= midpoint + 1, "{name}: {preview:?}"),
        }
        assert_eq!(
            screen.contains("No terminal running"),
            !running,
            "{name}:\n{screen}"
        );
        assert_eq!(
            env.view.split_capture_worker.is_some(),
            running || mode == ViewMode::Terminal,
            "{name}: the passive half polls only a pane that exists"
        );
    }
}
