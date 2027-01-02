//! Whether an agent's input box holds text a person typed, read from a coloured capture.
//!
//! Claude dims its suggestion text with SGR 2 (faint) and draws typed text in the default
//! foreground, so the style of each cell, not the text, separates a ghost from a draft. A
//! printing cell in an explicit colour matches neither and fails open as `Unknown`.

use regex::Regex;

/// What one capture shows on the agent's input line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputLine {
    /// Only whitespace and faint suggestion text.
    Empty,
    /// Text a person typed and has not submitted.
    Draft,
    /// No input box was found, or its text cannot be told apart: callers type as before.
    Unknown,
    /// A declared input-line rule could not read the pane.
    Unreadable,
}

/// What waiting for the input line to clear ended as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputLineWait<B> {
    /// The box is clear, or the agent has no input-line rule to read it with.
    Cleared,
    /// A person's draft stayed in the box for the whole budget.
    Busy,
    /// The caller recognized this blocker on the same read that would have cleared the box.
    Blocked(B),
    /// The pane could not be read, so a caller looking for a blocker saw nothing at all.
    Unreadable,
    /// A declared input-line rule could not establish an empty input box.
    InputUnreadable,
}

impl InputLine {
    pub const UNREADABLE_MESSAGE: &'static str =
        "The agent's input box could not be read, so nothing was typed. \
         Retry once the input box can be read.";

    pub const BUSY_MESSAGE: &'static str =
        "The agent's input box holds text someone typed and has not sent, so nothing was typed. \
         Send or clear it in the terminal, then retry.";
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cell {
    Blank,
    Faint,
    Typed,
    Coloured,
    Reverse,
}

#[derive(Default)]
struct Style {
    faint: bool,
    coloured: bool,
    reverse: bool,
}

impl Style {
    fn apply(&mut self, params: &str) {
        let mut tokens = params.split(';');
        while let Some(token) = tokens.next() {
            let code = token.split(':').next().unwrap_or("");
            match code.parse::<u16>().unwrap_or(0) {
                0 => *self = Self::default(),
                2 => self.faint = true,
                7 => self.reverse = true,
                22 => self.faint = false,
                27 => self.reverse = false,
                39 => self.coloured = false,
                30..=37 | 90..=97 => self.coloured = true,
                extended @ (38 | 48 | 58) => {
                    if extended == 38 {
                        self.coloured = true;
                    }
                    // `38;5;n` and `38;2;r;g;b` spread the colour over the following tokens.
                    if !token.contains(':') {
                        let skip = match tokens.next() {
                            Some("5") => 1,
                            Some("2") => 3,
                            _ => 0,
                        };
                        tokens.by_ref().take(skip).for_each(drop);
                    }
                }
                _ => {}
            }
        }
    }

    fn cell(&self, ch: char) -> Cell {
        if ch.is_whitespace() {
            Cell::Blank
        } else if self.faint {
            Cell::Faint
        } else if self.coloured {
            Cell::Coloured
        } else if self.reverse {
            Cell::Reverse
        } else {
            Cell::Typed
        }
    }
}

/// Each line's plain text and its cells' classes. SGR state carries across lines, as tmux
/// emits a style once and leaves it on until the next change.
fn styled_lines(capture: &str) -> Vec<(String, Vec<Cell>)> {
    let mut lines = vec![(String::new(), Vec::new())];
    let mut style = Style::default();
    let mut chars = capture.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            if c == 'm' {
                                style.apply(&params);
                            }
                            break;
                        }
                        params.push(c);
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' => lines.push((String::new(), Vec::new())),
            '\r' => {}
            ch => {
                let line = lines.last_mut().expect("starts with one line");
                line.0.push(ch);
                line.1.push(style.cell(ch));
            }
        }
    }
    lines
}

/// The box is the last two rules starting at column 0, with `prompt` on the row below the top
/// one. Every row a person types is indented, so typed text cannot pass for either; any other
/// layout is `Unknown`.
pub(super) fn classify(prompt: &Regex, capture: &str) -> InputLine {
    let lines = styled_lines(capture);
    let mut rules = lines
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, (text, _))| super::region::line_is_horizontal_rule(text.trim_end()))
        .map(|(row, _)| row);
    let (Some(bottom), Some(top)) = (rules.next(), rules.next()) else {
        return InputLine::Unknown;
    };
    // Adjacent rules leave no row for the prompt.
    if bottom == top + 1 {
        return InputLine::Unknown;
    }
    let (text, cells) = &lines[top + 1];
    let Some(glyph) = prompt.find(text) else {
        return InputLine::Unknown;
    };
    let glyph = text[..glyph.end()].chars().count();
    let mut cells = cells[glyph..]
        .iter()
        .chain(lines[top + 2..bottom].iter().flat_map(|(_, c)| c))
        .filter(|cell| **cell != Cell::Blank)
        .peekable();
    let mut coloured = false;
    let mut first = true;
    while let Some(cell) = cells.next() {
        match cell {
            Cell::Reverse if first && matches!(cells.peek(), Some(Cell::Faint)) => {}
            Cell::Typed | Cell::Reverse => return InputLine::Draft,
            Cell::Coloured => coloured = true,
            Cell::Blank | Cell::Faint => {}
        }
        first = false;
    }
    if coloured {
        InputLine::Unknown
    } else {
        InputLine::Empty
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/input-line");

    #[test]
    fn claude_input_line_reads_typed_text_and_skips_its_ghost() {
        let claude = |capture: &str| crate::tmux::detect::input_line("claude", capture);
        for (fixture, want) in [
            ("empty-0s", InputLine::Empty),
            ("empty-repo-6", InputLine::Empty),
            ("empty-after-clear", InputLine::Empty),
            ("light-empty", InputLine::Empty),
            ("draft-single", InputLine::Draft),
            ("light-draft-single", InputLine::Draft),
            ("draft-cursor-mid", InputLine::Draft),
            ("draft-multi", InputLine::Draft),
            ("draft-blank-first", InputLine::Draft),
            // A scrollback `❯` line above the box has bright text.
            ("ghost-postturn", InputLine::Empty),
            ("ghost-placeholder", InputLine::Empty),
            // One character typed over the suggestion: typing removes the ghost, so this is a draft.
            ("ghost-postturn-one-char", InputLine::Draft),
            ("ghost-placeholder-one-char", InputLine::Draft),
            ("draft-cursor-start-2131", InputLine::Draft),
            ("draft-cursor-start", InputLine::Draft),
            ("draft-ends-bare-prompt", InputLine::Draft),
            ("draft-rule-line", InputLine::Draft),
            ("draft-wrapped", InputLine::Draft),
            ("ghost-after-ctrl-c", InputLine::Empty),
        ] {
            let capture = std::fs::read_to_string(format!("{FIXTURES}/claude-{fixture}.ans"))
                .unwrap_or_else(|e| panic!("{fixture}: {e}"));
            assert_eq!(claude(&capture), want, "{fixture}");
        }
        const RULE: &str = "────────";
        for (capture, want) in [
            (
                format!("{RULE}\n\x1b[39m❯\u{a0}\x1b[38;5;244mgrey text\x1b[0m\n{RULE}"),
                InputLine::Unknown,
            ),
            (
                format!("{RULE}\n❯\u{a0}\x1b[38;2;1;2;3mx\x1b[39my\n{RULE}"),
                InputLine::Draft,
            ),
            (
                format!("{RULE}\n❯\u{a0}\x1b[2mwrapped\nghost\x1b[0m\n{RULE}"),
                InputLine::Empty,
            ),
            (
                format!("{RULE}\n❯\u{a0}keep this\n  ❯\u{a0}\n{RULE}"),
                InputLine::Draft,
            ),
            (
                format!("{RULE}\n\x1b[39m❯\u{a0}\x1b[7mL\x1b[0;2mist files\x1b[0m\n{RULE}"),
                InputLine::Empty,
            ),
            (
                format!("{RULE}\n\x1b[39m❯\u{a0}\x1b[7mL\x1b[27;2mist files\x1b[0m\n{RULE}"),
                InputLine::Empty,
            ),
            (
                format!("{RULE}\n❯\u{a0}\x1b[2;7mL\x1b[27mist files\x1b[0m\n{RULE}"),
                InputLine::Empty,
            ),
            (
                format!("{RULE}\n❯\u{a0}\x1b[7m \x1b[0m\n{RULE}"),
                InputLine::Empty,
            ),
            (
                format!("{RULE}\n❯\u{a0}\x1b[7mL\x1b[0mist\n{RULE}"),
                InputLine::Draft,
            ),
            (
                format!("{RULE}\n❯\u{a0}\x1b[7mL\x1b[0m\n{RULE}"),
                InputLine::Draft,
            ),
            (
                format!("{RULE}\n❯\u{a0}\x1b[2mgho\x1b[22;7mst\x1b[0m\n{RULE}"),
                InputLine::Draft,
            ),
            // Not the layout the rules expect: fail open.
            (
                format!("{RULE}\n❯ typed, no bottom rule"),
                InputLine::Unknown,
            ),
            (format!("  {RULE}\n❯ typed\n  {RULE}"), InputLine::Unknown),
            (format!("{RULE}\n  ❯ typed\n{RULE}"), InputLine::Unknown),
            (format!("{RULE}\n\n❯ typed\n{RULE}"), InputLine::Unknown),
            (format!("{RULE}\n{RULE}"), InputLine::Unknown),
            ("no box".to_string(), InputLine::Unknown),
        ] {
            assert_eq!(claude(&capture), want, "{capture:?}");
        }
        assert_eq!(
            classify(&Regex::new("─").unwrap(), &format!("{RULE}\n{RULE}")),
            InputLine::Unknown,
            "adjacent rules with a prompt that matches a rule"
        );
        assert_eq!(
            crate::tmux::detect::input_line("codex", &format!("{RULE}\n❯ typed\n{RULE}")),
            InputLine::Unknown,
            "an agent without an input_line table"
        );
    }

    #[test]
    fn antigravity_input_line_reads_empty_and_draft_composers() {
        let agy = |capture: &str| crate::tmux::detect::input_line("antigravity", capture);
        let top = "\x1b[90m────────";
        let bottom =
            "\x1b[90m────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[33m73%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──";
        for (body, want) in [
            ("\x1b[94m>\x1b[39m", InputLine::Empty),
            ("\x1b[94m>\x1b[39m ", InputLine::Empty),
            ("\x1b[94m>\x1b[39m fix status", InputLine::Draft),
        ] {
            let capture = format!("{top}\n{body}\n{bottom}\n? for shortcuts");
            assert_eq!(agy(&capture), want, "{body:?}");
        }
        assert_eq!(
            agy("Do you trust the contents?\n\x1b[94m> Yes, I trust this folder\x1b[39m"),
            InputLine::Unknown
        );
    }
}
