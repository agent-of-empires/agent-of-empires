//! First-run screen: what to get done first, and whether to work in the terminal or the
//! browser. Both answers go to the Daemon's setup record, so the web setup picks up where
//! this screen left off. Gated on `app_state.has_seen_welcome` and the web setup flags.

use crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;

use super::DialogResult;
use crate::tui::components::hover::paint_hover_bg;
use crate::tui::components::render_text_field;
use crate::tui::styles::Theme;

/// Where the first session runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Terminal,
    Browser,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeOutcome {
    /// Trimmed; empty when the user left it blank.
    pub goal: String,
    pub surface: Surface,
    /// The user let aoe write the hooks the agent needs; false when none were asked for.
    pub allow_hooks: bool,
    /// Skip the agent's own "trust this folder?" prompt; only offered for the terminal.
    pub pre_trust: bool,
    /// Let the dashboard install or update agents; only offered for the browser.
    pub allow_agent_install: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Goal,
    Surface,
    Hooks,
    Trust,
    Installs,
    Telemetry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Goal,
    Terminal,
    Browser,
    Hooks,
    Trust,
    Installs,
    Telemetry,
    Skip,
    Start,
}

/// What the screen shows about the machine it runs on.
#[derive(Debug, Clone)]
pub struct WelcomeContext {
    /// Where the first session starts, as shown to the user.
    pub project_label: String,
    /// The agent new sessions use.
    pub agent: String,
    /// False in a build without the web dashboard.
    pub browser_available: bool,
    /// Set when the agent needs hooks the user has not allowed yet, so the first session
    /// is not interrupted by a consent dialog.
    pub hooks_needed: bool,
    /// The agent asks to trust each folder before it reads a prompt, and pre-trust is off.
    pub trust_prompt: bool,
    /// The dashboard may not install agents yet, so a missing or outdated chat-view adapter
    /// would send a browser-only user back to the TUI.
    pub agent_install_off: bool,
    pub do_not_track: bool,
}

fn hover(frame: &mut Frame, area: Rect, on: bool, theme: &Theme) {
    if on {
        paint_hover_bg(frame, area, theme.selection);
    }
}

pub struct WelcomeDialog {
    context: WelcomeContext,
    goal: Input,
    focus: Field,
    surface: Surface,
    telemetry_opt_in: bool,
    /// The telemetry box was toggled, so even a skipped screen records the answer.
    telemetry_answered: bool,
    /// Off by default like the other consents: unticked, the creation dialog that lists
    /// every file and command asks instead.
    allow_hooks: bool,
    /// Off by default: trusting a folder is the user's call about that code.
    pre_trust: bool,
    /// Off by default: it lets the Daemon run npm installs on this computer.
    allow_agent_install: bool,
    targets: Vec<(Target, Rect)>,
    hovered: Option<Target>,
}

impl WelcomeDialog {
    pub fn new(context: WelcomeContext) -> Self {
        Self {
            context,
            goal: Input::default(),
            focus: Field::Goal,
            surface: Surface::Terminal,
            telemetry_opt_in: false,
            telemetry_answered: false,
            allow_hooks: false,
            pre_trust: false,
            allow_agent_install: false,
            targets: Vec::new(),
            hovered: None,
        }
    }

    /// The telemetry answer, if the user gave one, kept even when they skip the screen.
    pub fn telemetry_answer(&self) -> Option<bool> {
        (self.telemetry_answered && !self.context.do_not_track).then_some(self.telemetry_opt_in)
    }

    fn fields(&self) -> Vec<Field> {
        let mut fields = vec![Field::Goal, Field::Surface];
        if self.context.hooks_needed {
            fields.push(Field::Hooks);
        }
        if self.offers_trust() {
            fields.push(Field::Trust);
        }
        if self.offers_installs() {
            fields.push(Field::Installs);
        }
        if !self.context.do_not_track {
            fields.push(Field::Telemetry);
        }
        fields
    }

    fn move_focus(&mut self, step: isize) {
        let fields = self.fields();
        let current = fields.iter().position(|f| *f == self.focus).unwrap_or(0) as isize;
        let next = (current + step).rem_euclid(fields.len() as isize) as usize;
        self.focus = fields[next];
    }

    /// Chat view sessions never show the agent's trust prompt, so only the terminal asks.
    fn offers_trust(&self) -> bool {
        self.context.trust_prompt && self.surface == Surface::Terminal
    }

    fn offers_installs(&self) -> bool {
        self.context.agent_install_off && self.surface == Surface::Browser
    }

    fn set_surface(&mut self, surface: Surface) {
        if surface == Surface::Browser && !self.context.browser_available {
            return;
        }
        self.surface = surface;
    }

    fn toggle_telemetry(&mut self) {
        if self.context.do_not_track {
            return;
        }
        self.telemetry_opt_in = !self.telemetry_opt_in;
        self.telemetry_answered = true;
    }

    fn submit(&mut self) -> DialogResult<WelcomeOutcome> {
        // Seeing the unchecked box and pressing Start is an answer too.
        if !self.context.do_not_track {
            self.telemetry_answered = true;
        }
        DialogResult::Submit(WelcomeOutcome {
            goal: self.goal.value().trim().to_string(),
            surface: self.surface,
            allow_hooks: self.context.hooks_needed && self.allow_hooks,
            pre_trust: self.offers_trust() && self.pre_trust,
            allow_agent_install: self.offers_installs() && self.allow_agent_install,
        })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<WelcomeOutcome> {
        match key.code {
            KeyCode::Esc => return DialogResult::Cancel,
            KeyCode::Enter => return self.submit(),
            KeyCode::Tab => {
                self.move_focus(1);
                return DialogResult::Continue;
            }
            KeyCode::BackTab => {
                self.move_focus(-1);
                return DialogResult::Continue;
            }
            _ => {}
        }
        match self.focus {
            Field::Goal => match key.code {
                KeyCode::Down => self.focus = Field::Surface,
                _ => {
                    self.goal.handle_event(&Event::Key(key));
                }
            },
            Field::Surface => match key.code {
                KeyCode::Up | KeyCode::Char('k') if self.surface == Surface::Terminal => {
                    self.focus = Field::Goal;
                }
                KeyCode::Up | KeyCode::Char('k') => self.set_surface(Surface::Terminal),
                KeyCode::Down | KeyCode::Char('j') if self.surface == Surface::Terminal => {
                    if self.context.browser_available {
                        self.set_surface(Surface::Browser);
                    } else {
                        self.move_focus(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => self.move_focus(1),
                KeyCode::Char(' ') => self.set_surface(match self.surface {
                    Surface::Terminal => Surface::Browser,
                    Surface::Browser => Surface::Terminal,
                }),
                _ => {}
            },
            Field::Installs => match key.code {
                KeyCode::Char(' ') => self.allow_agent_install = !self.allow_agent_install,
                KeyCode::Up | KeyCode::Char('k') => self.move_focus(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_focus(1),
                _ => {}
            },
            Field::Trust => match key.code {
                KeyCode::Char(' ') => self.pre_trust = !self.pre_trust,
                KeyCode::Up | KeyCode::Char('k') => self.move_focus(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_focus(1),
                _ => {}
            },
            Field::Hooks => match key.code {
                KeyCode::Char(' ') => self.allow_hooks = !self.allow_hooks,
                KeyCode::Up | KeyCode::Char('k') => self.move_focus(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_focus(1),
                _ => {}
            },
            Field::Telemetry => match key.code {
                KeyCode::Char(' ') => self.toggle_telemetry(),
                KeyCode::Up | KeyCode::Char('k') => self.move_focus(-1),
                _ => {}
            },
        }
        DialogResult::Continue
    }

    pub fn handle_paste(&mut self, text: &str) {
        if self.focus == Field::Goal {
            super::paste_into_input(&mut self.goal, text);
        }
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let hovered = super::hit(&self.targets, col, row).filter(|t| *t != Target::Goal);
        let changed = hovered != self.hovered;
        self.hovered = hovered;
        changed
    }

    /// `Some` when the click hit a control; `None` lets the caller swallow it.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<WelcomeOutcome>> {
        let result = match super::hit(&self.targets, col, row)? {
            Target::Goal => {
                self.focus = Field::Goal;
                DialogResult::Continue
            }
            Target::Terminal => {
                self.focus = Field::Surface;
                self.set_surface(Surface::Terminal);
                DialogResult::Continue
            }
            Target::Browser => {
                self.focus = Field::Surface;
                self.set_surface(Surface::Browser);
                DialogResult::Continue
            }
            Target::Hooks => {
                self.focus = Field::Hooks;
                self.allow_hooks = !self.allow_hooks;
                DialogResult::Continue
            }
            Target::Trust => {
                self.focus = Field::Trust;
                self.pre_trust = !self.pre_trust;
                DialogResult::Continue
            }
            Target::Installs => {
                self.focus = Field::Installs;
                self.allow_agent_install = !self.allow_agent_install;
                DialogResult::Continue
            }
            Target::Telemetry => {
                self.focus = Field::Telemetry;
                self.toggle_telemetry();
                DialogResult::Continue
            }
            Target::Skip => DialogResult::Cancel,
            Target::Start => self.submit(),
        };
        Some(result)
    }

    pub fn wants_text_selection(&self) -> bool {
        false
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let height = 20
            + u16::from(self.context.hooks_needed)
            + u16::from(self.offers_trust())
            + u16::from(self.offers_installs());
        let dialog_area = super::centered_rect(area, 74, height);
        frame.render_widget(Clear, dialog_area);
        let block =
            super::toned_dialog_block(" Welcome to Agent of Empires ", theme.accent, theme.accent);
        let inner = block.inner(dialog_area).inner(Margin::new(2, 1));
        frame.render_widget(block, dialog_area);
        self.targets.clear();

        let text = Style::default().fg(theme.text);
        let dim = Style::default().fg(theme.dimmed);
        let heading = |focused: bool| {
            if focused {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.text).bold()
            }
        };
        let row = |offset: u16| Rect {
            x: inner.x,
            y: inner.y + offset,
            width: inner.width,
            height: 1,
        };

        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Building blocks for your own software factory", text.bold()),
                Span::styled(", on this machine.", text),
            ])),
            row(0),
        );
        frame.render_widget(
            Paragraph::new("What do you want to get done first?")
                .style(heading(self.focus == Field::Goal)),
            row(2),
        );
        let goal_row = row(3);
        render_text_field(
            frame,
            goal_row,
            "› ",
            &self.goal,
            self.focus == Field::Goal,
            Some("Optional: becomes the first prompt"),
            theme,
        );
        self.targets.push((Target::Goal, goal_row));
        frame.render_widget(
            Paragraph::new(format!("  in {}", self.context.project_label)).style(dim),
            row(4),
        );

        frame.render_widget(
            Paragraph::new("Where do you want to work?")
                .style(heading(self.focus == Field::Surface)),
            row(6),
        );
        let options = [
            (
                Target::Terminal,
                Surface::Terminal,
                "Here in the terminal",
                "the agent's own screen, beside your session list",
            ),
            (
                Target::Browser,
                Surface::Browser,
                "In the browser",
                if self.context.browser_available {
                    "chat view, your phone, notifications"
                } else {
                    "not in this build of aoe"
                },
            ),
        ];
        for (i, (target, surface, label, detail)) in options.into_iter().enumerate() {
            let rect = row(7 + i as u16);
            let selected = self.surface == surface;
            let enabled = surface == Surface::Terminal || self.context.browser_available;
            let marker = if selected { "▶ " } else { "  " };
            let label_style = match (enabled, selected) {
                (false, _) => dim,
                (true, true) => heading(self.focus == Field::Surface),
                (true, false) => text,
            };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(marker, Style::default().fg(theme.accent)),
                    Span::styled(format!("{label:<22}"), label_style),
                    Span::styled(detail, dim),
                ])),
                rect,
            );
            if enabled {
                hover(frame, rect, self.hovered == Some(target), theme);
                self.targets.push((target, rect));
            }
        }

        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Agent  ", dim),
                Span::styled(self.context.agent.clone(), text),
                Span::styled("   change it later in the new-session form", dim),
            ])),
            row(10),
        );

        let mut next = 11;
        if self.context.hooks_needed {
            let rect = row(next);
            let check = if self.allow_hooks { "[x]" } else { "[ ]" };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(format!("{check} "), heading(self.focus == Field::Hooks)),
                    Span::styled("Let aoe add status hooks to agent settings ", text),
                    Span::styled("(aoe hooks status)", dim),
                ])),
                rect,
            );
            hover(frame, rect, self.hovered == Some(Target::Hooks), theme);
            self.targets.push((Target::Hooks, rect));
            next += 1;
        }
        if self.offers_trust() {
            let rect = row(next);
            let check = if self.pre_trust { "[x]" } else { "[ ]" };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(format!("{check} "), heading(self.focus == Field::Trust)),
                    Span::styled("Skip the \"trust this folder?\" prompt ", text),
                    Span::styled("(in every session folder)", dim),
                ])),
                rect,
            );
            hover(frame, rect, self.hovered == Some(Target::Trust), theme);
            self.targets.push((Target::Trust, rect));
            next += 1;
        }
        if self.offers_installs() {
            let rect = row(next);
            let check = if self.allow_agent_install {
                "[x]"
            } else {
                "[ ]"
            };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(format!("{check} "), heading(self.focus == Field::Installs)),
                    Span::styled("Let the dashboard install and update agents ", text),
                    Span::styled("(runs npm as you)", dim),
                ])),
                rect,
            );
            hover(frame, rect, self.hovered == Some(Target::Installs), theme);
            self.targets.push((Target::Installs, rect));
            next += 1;
        }
        if self.context.do_not_track {
            frame.render_widget(
                Paragraph::new("Telemetry is off: DO_NOT_TRACK is set.").style(dim),
                row(next),
            );
        } else {
            let rect = row(next);
            let check = if self.telemetry_opt_in { "[x]" } else { "[ ]" };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(format!("{check} "), heading(self.focus == Field::Telemetry)),
                    Span::styled("Send anonymous usage counts ", text),
                    Span::styled("(never prompts, paths or names)", dim),
                ])),
                rect,
            );
            hover(frame, rect, self.hovered == Some(Target::Telemetry), theme);
            self.targets.push((Target::Telemetry, rect));
        }
        next += 2;

        frame.render_widget(
            Paragraph::new("Tab next field · ↑/↓ choose · Space toggle")
                .style(Style::default().fg(theme.hint).italic()),
            row(next),
        );
        let footer = row(next + 2);
        let skip = "[Esc Skip]";
        let start = match self.surface {
            Surface::Terminal => "[Enter Start →]",
            Surface::Browser => "[Enter Open browser →]",
        };
        let skip_rect = Rect {
            width: (skip.chars().count() as u16).min(footer.width),
            ..footer
        };
        // Right-aligned, but never over Skip: a narrow footer clips Start instead, so each
        // click target is the label drawn there.
        let start_x = (footer.x + footer.width.saturating_sub(start.chars().count() as u16))
            .max(skip_rect.right() + 1)
            .min(footer.right());
        let start_rect = Rect {
            x: start_x,
            width: footer.right() - start_x,
            ..footer
        };
        frame.render_widget(Paragraph::new(skip).style(dim), skip_rect);
        frame.render_widget(
            Paragraph::new(start).style(Style::default().fg(theme.accent).bold()),
            start_rect,
        );
        hover(frame, skip_rect, self.hovered == Some(Target::Skip), theme);
        hover(
            frame,
            start_rect,
            self.hovered == Some(Target::Start),
            theme,
        );
        self.targets.push((Target::Skip, skip_rect));
        self.targets.push((Target::Start, start_rect));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::{key, shift_key};

    fn dialog(browser_available: bool, do_not_track: bool) -> WelcomeDialog {
        with_hooks(browser_available, do_not_track, false)
    }

    fn with_hooks(
        browser_available: bool,
        do_not_track: bool,
        hooks_needed: bool,
    ) -> WelcomeDialog {
        WelcomeDialog::new(WelcomeContext {
            project_label: "~/code/app (git)".into(),
            agent: "claude".into(),
            browser_available,
            hooks_needed,
            trust_prompt: false,
            agent_install_off: false,
            do_not_track,
        })
    }

    fn press(dialog: &mut WelcomeDialog, keys: &[KeyEvent]) -> DialogResult<WelcomeOutcome> {
        let mut last = DialogResult::Continue;
        for k in keys {
            last = dialog.handle_key(*k);
        }
        last
    }

    #[test]
    fn keys_pick_the_goal_and_surface() {
        use KeyCode::*;
        let typed = |text: &str| text.chars().map(|c| key(Char(c))).collect::<Vec<_>>();
        let cases: Vec<(bool, Vec<KeyEvent>, &str, Surface)> = vec![
            // Enter starts from the goal field, trimmed.
            (
                true,
                [typed(" fix login "), vec![key(Enter)]].concat(),
                "fix login",
                Surface::Terminal,
            ),
            // Down leaves the goal; Down again picks the browser.
            (
                true,
                vec![key(Down), key(Down), key(Enter)],
                "",
                Surface::Browser,
            ),
            // Tab and Space reach and flip the same choice.
            (
                true,
                vec![key(Tab), key(Char(' ')), key(Enter)],
                "",
                Surface::Browser,
            ),
            // Up from the browser comes back to the terminal.
            (
                true,
                vec![key(Down), key(Down), key(Up), key(Enter)],
                "",
                Surface::Terminal,
            ),
            // Without the dashboard the browser cannot be picked.
            (
                false,
                vec![key(Down), key(Down), key(Enter)],
                "",
                Surface::Terminal,
            ),
            (
                false,
                vec![key(Tab), key(Char(' ')), key(Enter)],
                "",
                Surface::Terminal,
            ),
            // Typing `j` in the goal is text, not navigation.
            (
                true,
                [typed("j"), vec![key(Enter)]].concat(),
                "j",
                Surface::Terminal,
            ),
        ];
        for (browser, keys, goal, surface) in cases {
            let mut d = dialog(browser, false);
            match press(&mut d, &keys) {
                DialogResult::Submit(outcome) => {
                    assert_eq!(outcome.goal, goal, "{keys:?}");
                    assert_eq!(outcome.surface, surface, "{keys:?}");
                }
                _ => panic!("expected a submit for {keys:?}"),
            }
        }
    }

    #[test]
    fn hook_consent_is_off_unless_ticked_and_only_asked_when_needed() {
        use KeyCode::*;
        for (needed, keys, allowed) in [
            (true, vec![key(Enter)], false),
            // Tab past the surface reaches the hooks box; Space ticks it.
            (
                true,
                vec![key(Tab), key(Tab), key(Char(' ')), key(Enter)],
                true,
            ),
            // Without hooks to ask about, the same keys land on telemetry instead.
            (
                false,
                vec![key(Tab), key(Tab), key(Char(' ')), key(Enter)],
                false,
            ),
            (false, vec![key(Enter)], false),
        ] {
            let mut d = with_hooks(true, false, needed);
            let DialogResult::Submit(outcome) = press(&mut d, &keys) else {
                panic!("expected a submit for {keys:?}");
            };
            assert_eq!(outcome.allow_hooks, allowed, "needed={needed} {keys:?}");
        }
    }

    #[test]
    fn folder_trust_is_off_unless_ticked_and_only_offered_for_the_terminal() {
        use KeyCode::*;
        let trusting = || {
            let mut d = dialog(true, true);
            d.context.trust_prompt = true;
            d
        };
        for (keys, pre_trust) in [
            (vec![key(Enter)], false),
            (vec![key(Tab), key(Tab), key(Char(' ')), key(Enter)], true),
            // Picking the browser hides the row, so a tick made before does not count.
            (
                vec![
                    key(Tab),
                    key(Tab),
                    key(Char(' ')),
                    shift_key(BackTab),
                    key(Char(' ')),
                    key(Enter),
                ],
                false,
            ),
        ] {
            let DialogResult::Submit(outcome) = press(&mut trusting(), &keys) else {
                panic!("expected a submit for {keys:?}");
            };
            assert_eq!(outcome.pre_trust, pre_trust, "{keys:?}");
        }
    }

    #[test]
    fn agent_installs_are_off_unless_ticked_and_only_offered_for_the_browser() {
        use KeyCode::*;
        let offering = || {
            let mut d = dialog(true, true);
            d.context.agent_install_off = true;
            d
        };
        for (keys, allowed) in [
            // Browser picked, the next field is the installs box.
            (
                vec![key(Down), key(Down), key(Tab), key(Char(' ')), key(Enter)],
                true,
            ),
            (vec![key(Down), key(Down), key(Enter)], false),
            // Back to the terminal after ticking: the box is gone and does not count.
            (
                vec![
                    key(Down),
                    key(Down),
                    key(Tab),
                    key(Char(' ')),
                    shift_key(BackTab),
                    key(Up),
                    key(Enter),
                ],
                false,
            ),
        ] {
            let DialogResult::Submit(outcome) = press(&mut offering(), &keys) else {
                panic!("expected a submit for {keys:?}");
            };
            assert_eq!(outcome.allow_agent_install, allowed, "{keys:?}");
        }
    }

    #[test]
    fn a_telemetry_answer_survives_skip_but_is_never_invented() {
        use KeyCode::*;
        let toggle = [key(Tab), key(Tab), key(Char(' '))];
        for (dnt, keys, ends, answer) in [
            // Skipping without touching the box records nothing.
            (false, vec![key(Esc)], "cancel", None),
            // A ticked box is kept even when the screen is skipped.
            (
                false,
                [toggle.to_vec(), vec![key(Esc)]].concat(),
                "cancel",
                Some(true),
            ),
            // Starting with the box unticked is a decline.
            (false, vec![key(Enter)], "submit", Some(false)),
            // DO_NOT_TRACK hides the box: Tab never reaches it and nothing is sent.
            (
                true,
                [toggle.to_vec(), vec![key(Enter)]].concat(),
                "submit",
                None,
            ),
            (
                true,
                vec![shift_key(BackTab), key(Char(' ')), key(Enter)],
                "submit",
                None,
            ),
        ] {
            let mut d = dialog(true, dnt);
            let result = press(&mut d, &keys);
            let ended = match result {
                DialogResult::Cancel => "cancel",
                DialogResult::Submit(_) => "submit",
                DialogResult::Continue => "continue",
            };
            assert_eq!(ended, ends, "{keys:?}");
            assert_eq!(d.telemetry_answer(), answer, "dnt={dnt} {keys:?}");
        }
    }

    /// A narrow footer clips Start rather than drawing it over Skip, so a click lands on
    /// the action shown under the pointer.
    #[test]
    fn start_and_skip_never_share_a_click_target() {
        use ratatui::backend::TestBackend;
        for width in [26, 40, 80] {
            let mut d = dialog(true, false);
            let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
            terminal
                .draw(|frame| d.render(frame, frame.area(), &Theme::default()))
                .unwrap();
            let rect = |target| d.targets.iter().find(|(t, _)| *t == target).unwrap().1;
            let (skip, start) = (rect(Target::Skip), rect(Target::Start));
            assert!(!skip.intersects(start), "width {width}: {skip:?} {start:?}");
            for (col, ends) in [(skip.right() - 1, "cancel"), (start.x, "submit")] {
                let ended = match d.handle_click(col, start.y) {
                    Some(DialogResult::Cancel) => "cancel",
                    Some(DialogResult::Submit(_)) => "submit",
                    _ => "none",
                };
                assert_eq!(ended, ends, "width {width} col {col}");
            }
        }
    }
}
