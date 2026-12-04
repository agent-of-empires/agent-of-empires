//! First-run screen in two pages: whether to work in the terminal or the browser, then the
//! consents the first session needs there. The answer goes to the Daemon's setup record, so the web setup picks
//! up where this screen left off. Gated on `app_state.has_seen_welcome` and the web setup flags.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::components::hover::paint_hover_bg;
use crate::tui::styles::Theme;

/// Where the first session runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Terminal,
    Browser,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeOutcome {
    pub surface: Surface,
    /// The user let aoe write the hooks the agent needs; false when none were asked for.
    pub allow_hooks: bool,
    /// Skip the agent's own "trust this folder?" prompt; only offered for the terminal.
    pub pre_trust: bool,
    /// Let the dashboard install or update agents; only offered for the browser.
    pub allow_agent_install: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Surface,
    Consents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Surface,
    Hooks,
    Trust,
    Installs,
    Telemetry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Terminal,
    Browser,
    Hooks,
    Trust,
    Installs,
    Telemetry,
    Skip,
    Back,
    Next,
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
    page: Page,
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
            page: Page::Surface,
            focus: Field::Surface,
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

    /// The second page's rows, for the surface picked on the first.
    fn consent_fields(&self) -> Vec<Field> {
        let mut fields = Vec::new();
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
        let fields = self.consent_fields();
        if fields.is_empty() {
            return;
        }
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
            surface: self.surface,
            allow_hooks: self.context.hooks_needed && self.allow_hooks,
            pre_trust: self.offers_trust() && self.pre_trust,
            allow_agent_install: self.offers_installs() && self.allow_agent_install,
        })
    }

    /// Enter on the first page: on to the consents, or straight to Start when there are none.
    fn next(&mut self) -> DialogResult<WelcomeOutcome> {
        match (self.page, self.consent_fields().first()) {
            (Page::Surface, Some(&first)) => {
                self.page = Page::Consents;
                self.focus = first;
                DialogResult::Continue
            }
            _ => self.submit(),
        }
    }

    fn click_toggle(&mut self, field: Field) -> DialogResult<WelcomeOutcome> {
        self.focus = field;
        self.toggle(field);
        DialogResult::Continue
    }

    fn back(&mut self) {
        self.page = Page::Surface;
        self.focus = Field::Surface;
    }

    fn toggle(&mut self, field: Field) {
        match field {
            Field::Hooks => self.allow_hooks = !self.allow_hooks,
            Field::Trust => self.pre_trust = !self.pre_trust,
            Field::Installs => self.allow_agent_install = !self.allow_agent_install,
            Field::Telemetry => self.toggle_telemetry(),
            Field::Surface => {}
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<WelcomeOutcome> {
        if self.page == Page::Surface {
            match key.code {
                KeyCode::Esc => return DialogResult::Cancel,
                KeyCode::Enter => return self.next(),
                KeyCode::Up | KeyCode::Char('k') => self.set_surface(Surface::Terminal),
                KeyCode::Down | KeyCode::Char('j') => self.set_surface(Surface::Browser),
                KeyCode::Char(' ') | KeyCode::Tab | KeyCode::BackTab => {
                    self.set_surface(match self.surface {
                        Surface::Terminal => Surface::Browser,
                        Surface::Browser => Surface::Terminal,
                    })
                }
                _ => {}
            }
            return DialogResult::Continue;
        }
        match key.code {
            KeyCode::Esc => self.back(),
            KeyCode::Enter => return self.submit(),
            KeyCode::Tab | KeyCode::Down | KeyCode::Char('j') => self.move_focus(1),
            KeyCode::BackTab | KeyCode::Up | KeyCode::Char('k') => self.move_focus(-1),
            KeyCode::Char(' ') => self.toggle(self.focus),
            _ => {}
        }
        DialogResult::Continue
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let hovered = super::hit(&self.targets, col, row);
        let changed = hovered != self.hovered;
        self.hovered = hovered;
        changed
    }

    /// `Some` when the click hit a control; `None` lets the caller swallow it.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<WelcomeOutcome>> {
        let result = match super::hit(&self.targets, col, row)? {
            Target::Terminal => {
                self.set_surface(Surface::Terminal);
                DialogResult::Continue
            }
            Target::Browser => {
                self.set_surface(Surface::Browser);
                DialogResult::Continue
            }
            Target::Hooks => self.click_toggle(Field::Hooks),
            Target::Trust => self.click_toggle(Field::Trust),
            Target::Installs => self.click_toggle(Field::Installs),
            Target::Telemetry => self.click_toggle(Field::Telemetry),
            Target::Skip => DialogResult::Cancel,
            Target::Back => {
                self.back();
                DialogResult::Continue
            }
            Target::Next => self.next(),
        };
        Some(result)
    }

    pub fn wants_text_selection(&self) -> bool {
        false
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // Rows inside the border: the page's own, a gap, the key hint, a gap, the footer.
        let body = match self.page {
            Page::Surface => 8,
            Page::Consents => 3 + self.consent_rows(),
        };
        let dialog_area = super::centered_rect(area, 74, body + 4 + 4);
        frame.render_widget(Clear, dialog_area);
        let block =
            super::toned_dialog_block(" Welcome to Agent of Empires ", theme.accent, theme.accent);
        let inner = block.inner(dialog_area).inner(Margin::new(2, 1));
        frame.render_widget(block, dialog_area);
        self.targets.clear();

        let row = |offset: u16| Rect {
            x: inner.x,
            y: inner.y + offset,
            width: inner.width,
            height: 1,
        };
        let (hint, back, next) = match self.page {
            Page::Surface => {
                self.render_surface_page(frame, theme, row);
                let next = if self.consent_fields().is_empty() {
                    self.start_label()
                } else {
                    "[Enter Next →]"
                };
                ("↑/↓ choose", ("[Esc Skip]", Target::Skip), next)
            }
            Page::Consents => {
                self.render_consents_page(frame, theme, row);
                (
                    "↑/↓ move · Space toggle",
                    ("[Esc Back]", Target::Back),
                    self.start_label(),
                )
            }
        };
        frame.render_widget(
            Paragraph::new(hint).style(Style::default().fg(theme.hint).italic()),
            row(body + 1),
        );
        self.render_footer(frame, theme, row(body + 3), back, next);
    }

    fn start_label(&self) -> &'static str {
        match self.surface {
            Surface::Terminal => "[Enter Start →]",
            Surface::Browser => "[Enter Open browser →]",
        }
    }

    /// The consent page's checkbox rows, plus the DO_NOT_TRACK note in place of usage counts.
    fn consent_rows(&self) -> u16 {
        let fields = self.consent_fields().len() as u16;
        fields + u16::from(self.context.do_not_track)
    }

    fn render_surface_page(&mut self, frame: &mut Frame, theme: &Theme, row: impl Fn(u16) -> Rect) {
        let text = Style::default().fg(theme.text);
        let dim = Style::default().fg(theme.dimmed);
        let accent = Style::default().fg(theme.accent).bold();
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Building blocks for your own software factory", text.bold()),
                Span::styled(", on this machine.", text),
            ])),
            row(0),
        );
        frame.render_widget(
            Paragraph::new("Where do you want to work?").style(accent),
            row(2),
        );
        let options = [
            (
                Target::Terminal,
                Surface::Terminal,
                "Here in the terminal",
                "the agent's screen beside your session list",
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
            let rect = row(3 + i as u16);
            let selected = self.surface == surface;
            let enabled = surface == Surface::Terminal || self.context.browser_available;
            let marker = if selected { "▶ " } else { "  " };
            let label_style = match (enabled, selected) {
                (false, _) => dim,
                (true, true) => accent,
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
            row(6),
        );
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Folder ", dim),
                Span::styled(self.context.project_label.clone(), text),
            ])),
            row(7),
        );
    }

    fn render_consents_page(
        &mut self,
        frame: &mut Frame,
        theme: &Theme,
        row: impl Fn(u16) -> Rect,
    ) {
        let text = Style::default().fg(theme.text);
        let dim = Style::default().fg(theme.dimmed);
        let where_ = match self.surface {
            Surface::Terminal => "in the terminal",
            Surface::Browser => "in the browser",
        };
        frame.render_widget(
            Paragraph::new(format!("Before your first session {where_}"))
                .style(Style::default().fg(theme.accent).bold()),
            row(0),
        );
        frame.render_widget(
            Paragraph::new("Each stays off unless you tick it.").style(dim),
            row(1),
        );
        let mut next = 3;
        for field in self.consent_fields() {
            let (target, checked, label, detail) = match field {
                Field::Hooks => (
                    Target::Hooks,
                    self.allow_hooks,
                    "Let aoe add status hooks to agent settings ",
                    "(aoe hooks status)",
                ),
                Field::Trust => (
                    Target::Trust,
                    self.pre_trust,
                    "Skip \"trust this folder?\" ",
                    "(every folder, runs its own hooks)",
                ),
                Field::Installs => (
                    Target::Installs,
                    self.allow_agent_install,
                    "Let the dashboard install and update agents ",
                    "(runs npm as you)",
                ),
                Field::Telemetry => (
                    Target::Telemetry,
                    self.telemetry_opt_in,
                    "Send anonymous usage counts ",
                    "(never prompts, paths or names)",
                ),
                Field::Surface => continue,
            };
            let rect = row(next);
            let check = if checked { "[x] " } else { "[ ] " };
            let check_style = if self.focus == field {
                Style::default().fg(theme.accent).bold()
            } else {
                text.bold()
            };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(check, check_style),
                    Span::styled(label, text),
                    Span::styled(detail, dim),
                ])),
                rect,
            );
            hover(frame, rect, self.hovered == Some(target), theme);
            self.targets.push((target, rect));
            next += 1;
        }
        if self.context.do_not_track {
            frame.render_widget(
                Paragraph::new("Telemetry is off: DO_NOT_TRACK is set.").style(dim),
                row(next),
            );
        }
    }

    fn render_footer(
        &mut self,
        frame: &mut Frame,
        theme: &Theme,
        footer: Rect,
        (back, back_target): (&str, Target),
        next: &str,
    ) {
        let back_rect = Rect {
            width: (back.chars().count() as u16).min(footer.width),
            ..footer
        };
        // Right-aligned, but never over the left action: a narrow footer clips the right one
        // instead, so each click target is the label drawn there.
        let next_x = (footer.x + footer.width.saturating_sub(next.chars().count() as u16))
            .max(back_rect.right() + 1)
            .min(footer.right());
        let next_rect = Rect {
            x: next_x,
            width: footer.right() - next_x,
            ..footer
        };
        frame.render_widget(
            Paragraph::new(back).style(Style::default().fg(theme.dimmed)),
            back_rect,
        );
        frame.render_widget(
            Paragraph::new(next).style(Style::default().fg(theme.accent).bold()),
            next_rect,
        );
        hover(frame, back_rect, self.hovered == Some(back_target), theme);
        hover(frame, next_rect, self.hovered == Some(Target::Next), theme);
        self.targets.push((back_target, back_rect));
        self.targets.push((Target::Next, next_rect));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::key;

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

    fn screen(d: &mut WelcomeDialog) -> String {
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal
            .draw(|frame| d.render(frame, frame.area(), &Theme::default()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        buffer.content().iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn where_to_work_and_the_consents_are_separate_pages() {
        use KeyCode::*;
        let mut d = with_hooks(true, false, true);
        let first = screen(&mut d);
        assert!(first.contains("Where do you want to work?"), "{first}");
        assert!(!first.contains("status hooks"), "{first}");
        assert!(first.contains("Enter Next"), "{first}");

        assert!(matches!(
            press(&mut d, &[key(Enter)]),
            DialogResult::Continue
        ));
        let second = screen(&mut d);
        assert!(second.contains("status hooks"), "{second}");
        assert!(second.contains("usage counts"), "{second}");
        assert!(!second.contains("Where do you want to work?"), "{second}");
        assert!(second.contains("Esc Back"), "{second}");

        // Esc goes back and keeps the ticks; Enter twice then starts with them.
        press(&mut d, &[key(Char(' ')), key(Esc)]);
        assert!(screen(&mut d).contains("Where do you want to work?"));
        let DialogResult::Submit(outcome) = press(&mut d, &[key(Enter), key(Enter)]) else {
            panic!("expected a submit");
        };
        assert!(outcome.allow_hooks);
    }

    #[test]
    fn keys_pick_the_surface() {
        use KeyCode::*;
        // With nothing to consent to, Enter on the first page starts.
        for (browser, keys, surface) in [
            (true, vec![key(Enter)], Surface::Terminal),
            (true, vec![key(Down), key(Enter)], Surface::Browser),
            (true, vec![key(Char('j')), key(Enter)], Surface::Browser),
            (true, vec![key(Char(' ')), key(Enter)], Surface::Browser),
            (
                true,
                vec![key(Down), key(Up), key(Enter)],
                Surface::Terminal,
            ),
            // Without the dashboard the browser cannot be picked.
            (false, vec![key(Down), key(Enter)], Surface::Terminal),
            (false, vec![key(Char(' ')), key(Enter)], Surface::Terminal),
        ] {
            let DialogResult::Submit(outcome) = press(&mut dialog(browser, true), &keys) else {
                panic!("expected a submit for {keys:?}");
            };
            assert_eq!(outcome.surface, surface, "{keys:?}");
        }
    }

    #[test]
    fn hook_consent_is_off_unless_ticked_and_only_asked_when_needed() {
        use KeyCode::*;
        for (needed, keys, allowed) in [
            (true, vec![key(Enter), key(Enter)], false),
            // The consent page opens on the hooks box; Space ticks it.
            (true, vec![key(Enter), key(Char(' ')), key(Enter)], true),
            // Without hooks to ask about, the same keys land on telemetry instead.
            (false, vec![key(Enter), key(Char(' ')), key(Enter)], false),
            (false, vec![key(Enter), key(Enter)], false),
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
            (vec![key(Enter), key(Enter)], false),
            (vec![key(Enter), key(Char(' ')), key(Enter)], true),
            // Back to pick the browser: the row is gone, so the tick made before does not count.
            (
                vec![key(Enter), key(Char(' ')), key(Esc), key(Down), key(Enter)],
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
            (
                vec![key(Down), key(Enter), key(Char(' ')), key(Enter)],
                true,
            ),
            (vec![key(Down), key(Enter), key(Enter)], false),
            // Back to the terminal after ticking: the box is gone and does not count.
            (
                vec![
                    key(Down),
                    key(Enter),
                    key(Char(' ')),
                    key(Esc),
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
        let toggle = [key(Enter), key(Char(' '))];
        for (dnt, keys, ends, answer) in [
            // Skipping without touching the box records nothing.
            (false, vec![key(Esc)], "cancel", None),
            // A ticked box is kept even when the screen is then skipped from the first page.
            (
                false,
                [toggle.to_vec(), vec![key(Esc), key(Esc)]].concat(),
                "cancel",
                Some(true),
            ),
            // Starting with the box unticked is a decline.
            (false, vec![key(Enter), key(Enter)], "submit", Some(false)),
            // DO_NOT_TRACK hides the box, and with nothing else to ask Enter starts.
            (true, vec![key(Enter)], "submit", None),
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

    /// A narrow footer clips the right action rather than drawing it over the left one, so a
    /// click lands on the action shown under the pointer.
    #[test]
    fn start_and_skip_never_share_a_click_target() {
        use ratatui::backend::TestBackend;
        for width in [26, 40, 80] {
            // Nothing to consent to, so the right action is Start.
            let mut d = dialog(true, true);
            let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
            terminal
                .draw(|frame| d.render(frame, frame.area(), &Theme::default()))
                .unwrap();
            let rect = |target| d.targets.iter().find(|(t, _)| *t == target).unwrap().1;
            let (skip, start) = (rect(Target::Skip), rect(Target::Next));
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
