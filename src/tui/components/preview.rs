//! Preview panel component

use std::time::Duration;

use ansi_to_tui::IntoText;
use ratatui::prelude::*;
use ratatui::widgets::*;

use crate::session::Instance;
use crate::tui::styles::Theme;

pub(crate) const RECOVERY_BANNER_ROWS: u16 = 8;

/// Cached ANSI parse borrowed by the renderer.
pub struct CachedPreview<'a> {
    /// `None` means the source `content` was empty.
    pub text: Option<&'a Text<'static>>,
    /// No frame has landed for the displayed session yet, so an empty
    /// `text` says nothing about its pane: paint nothing rather than the
    /// "No output available" hint, which would blink while a just-selected
    /// session fills.
    pub pending: bool,
}

impl<'a> CachedPreview<'a> {
    pub fn new(text: Option<&'a Text<'static>>, pending: bool) -> Self {
        Self { text, pending }
    }
}

/// Agent info-header rows, shared by painting, scrolling, and pane sizing.
pub fn agent_info_height(instance: &Instance) -> u16 {
    let base: u16 = 3; // profile+tool / path / status
    let sandbox_lines: u16 = if instance.is_sandboxed() { 1 } else { 0 };
    if let Some(wt) = instance.worktree_info.as_ref() {
        // blank + header + branch + main (+ optional base)
        let base_branch_line: u16 = if wt.base_branch.is_some() { 1 } else { 0 };
        base + sandbox_lines + 4 + base_branch_line
    } else {
        base + sandbox_lines
    }
}

/// Row count of the Terminal-view (and Tool-view) info header
/// (title / path / status, plus one optional sandbox row) for
/// `instance`.
///
/// Symmetric with [`agent_info_height`]: the live-send sync resize
/// against a terminal target needs the OUTPUT portion of the preview
/// pane, which is `inner.height - terminal_info_height(inst) - 1`
/// (info header + one row for the inner ` Terminal Output ` banner).
pub fn terminal_info_height(instance: &Instance) -> u16 {
    let base: u16 = 3; // title / path / status
    let sandbox_lines: u16 = if instance.sandbox_info.as_ref().is_some_and(|s| s.enabled) {
        1
    } else {
        0
    };
    base + sandbox_lines
}

/// Shared preview geometry. `output.height` controls scrolling and pane sizing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreviewLayout {
    /// The info-header rect, present iff the header is shown (header toggle on
    /// and the viewport is not compact).
    pub info: Option<Rect>,
    /// The inner ` Output ` / ` Terminal Output ` banner row, present exactly
    /// when `info` is (it visually separates the header from the body).
    pub banner: Option<Rect>,
    pub recovery: Option<Rect>,
    /// Where captured agent/terminal output paints. `output.height` is the
    /// authoritative visible-row count for scrolling and pane sizing.
    pub output: Rect,
}

impl PreviewLayout {
    /// Split `area` (the preview block's inner rect) into header / banner /
    /// output. With the header hidden (toggle off) or the viewport compact, the
    /// output claims the whole `area` and there is no banner. Otherwise the
    /// header takes the top `info_height` rows, a one-row banner follows, and
    /// the output gets the rest, clamped so a pane shorter than that chrome
    /// yields a zero-height output instead of underflowing.
    pub(crate) fn compute(area: Rect, compact: bool, show_info: bool, info_height: u16) -> Self {
        if compact || !show_info {
            return Self {
                info: None,
                banner: None,
                recovery: None,
                output: area,
            };
        }
        let chrome = info_height.saturating_add(1).min(area.height);
        let info_h = info_height.min(area.height);
        let info = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: info_h,
        };
        // The banner row only exists when the pane had room for it on top of
        // the header (i.e. `chrome` reached `info_height + 1`).
        let banner = if chrome > info_h {
            Some(Rect {
                x: area.x,
                y: area.y + info_h,
                width: area.width,
                height: 1,
            })
        } else {
            None
        };
        let output = Rect {
            x: area.x,
            y: area.y + chrome,
            width: area.width,
            height: area.height - chrome,
        };
        Self {
            info: Some(info),
            banner,
            recovery: None,
            output,
        }
    }

    pub(crate) fn with_recovery(
        mut self,
        recovery: Option<&crate::session::SessionRecovery>,
    ) -> Self {
        if recovery.is_some() {
            let height = self
                .output
                .height
                .saturating_sub(3)
                .min(RECOVERY_BANNER_ROWS);
            self.recovery = Some(Rect {
                height,
                ..self.output
            });
            self.output.y += height;
            self.output.height -= height;
        }
        self
    }
}

pub struct Preview;

impl Preview {
    #[allow(clippy::too_many_arguments)]
    pub fn render_terminal_preview(
        frame: &mut Frame,
        area: Rect,
        instance: &Instance,
        terminal_presence: crate::session::PanePresence,
        cached_output: CachedPreview<'_>,
        scroll_offset: u16,
        theme: &Theme,
        compact: bool,
        show_info: bool,
        activate_key: &str,
    ) {
        use crate::session::PanePresence;
        // One source of truth for the header / banner / output split. Compact
        // viewports and the hidden-header toggle both collapse to "output owns
        // the whole area" inside `PreviewLayout::compute`.
        let layout =
            PreviewLayout::compute(area, compact, show_info, terminal_info_height(instance));

        if let Some(info_area) = layout.info {
            // Minimal info for terminal view.
            let mut info_lines = vec![
                Line::from(vec![
                    Span::styled("Title:   ", Style::default().fg(theme.dimmed)),
                    Span::styled(&instance.title, Style::default().fg(theme.text).bold()),
                ]),
                Line::from(vec![
                    Span::styled("Path:    ", Style::default().fg(theme.dimmed)),
                    Span::styled(
                        shorten_path(&instance.project_path),
                        Style::default().fg(theme.text),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("Status:  ", Style::default().fg(theme.dimmed)),
                    Span::styled(
                        match terminal_presence {
                            PanePresence::Alive => "Running",
                            PanePresence::Dead => "Exited",
                            PanePresence::Absent => "Not started",
                            PanePresence::Unknown => "Unknown",
                        },
                        Style::default().fg(if terminal_presence == PanePresence::Alive {
                            theme.terminal_active
                        } else {
                            theme.dimmed
                        }),
                    ),
                ]),
            ];
            if let Some(sandbox) = &instance.sandbox_info {
                if sandbox.enabled {
                    info_lines.push(Line::from(vec![
                        Span::styled("Sandbox: ", Style::default().fg(theme.dimmed)),
                        Span::styled(&sandbox.container_name, Style::default().fg(theme.sandbox)),
                    ]));
                }
            }
            frame.render_widget(Paragraph::new(info_lines), info_area);
        }

        // `output.height` is the authoritative visible-row count; no separate
        // banner subtraction (that lives entirely in `PreviewLayout::compute`).
        let visible_height = layout.output.height as usize;
        // Preserve captured output for exited or temporarily unobservable panes.
        let parsed_output = if terminal_presence != PanePresence::Absent {
            cached_output.text
        } else {
            None
        };
        let line_count = parsed_output.map_or(0, |t| t.lines.len());

        // The inner ` Terminal Output ` banner is present exactly when the info
        // section is: with it hidden the outer block title already names the
        // view, so the body claims the freed row.
        if let Some(banner) = layout.banner {
            let mut block = Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(theme.border))
                .title(" Terminal Output ")
                .title_style(Style::default().fg(theme.dimmed));
            if let Some(indicator) =
                format_scroll_indicator(line_count, visible_height, scroll_offset)
            {
                block = block.title_top(
                    Line::from(indicator)
                        .right_aligned()
                        .style(Style::default().fg(theme.dimmed)),
                );
            }
            frame.render_widget(block, banner_block_area(layout.output, banner));
        }

        let inner = layout.output;
        if terminal_presence == PanePresence::Absent {
            let hint = Paragraph::new(if activate_key.is_empty() {
                "Terminal not started".to_string()
            } else {
                format!("Press {activate_key} to start terminal")
            })
            .style(Style::default().fg(theme.dimmed))
            .alignment(Alignment::Center);
            frame.render_widget(hint, inner);
        } else if let Some(output_text) = parsed_output {
            render_scrolled_output(
                frame,
                inner,
                output_text,
                line_count,
                visible_height,
                scroll_offset,
                Style::default().fg(theme.text),
            );
        } else if !cached_output.pending {
            let hint = Paragraph::new(match terminal_presence {
                PanePresence::Unknown => "Terminal status unavailable".to_string(),
                PanePresence::Dead if activate_key.is_empty() => "Terminal exited".to_string(),
                PanePresence::Dead => format!("Terminal exited; press {activate_key} to restart"),
                _ => "No output available".to_string(),
            })
            .style(Style::default().fg(theme.dimmed))
            .alignment(Alignment::Center);
            frame.render_widget(hint, inner);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_with_cache(
        frame: &mut Frame,
        area: Rect,
        instance: &Instance,
        recovery: Option<&crate::session::SessionRecovery>,
        recovery_current: bool,
        cached_output: CachedPreview<'_>,
        scroll_offset: u16,
        theme: &Theme,
        idle_decay_window: Duration,
        compact: bool,
        show_info: bool,
    ) {
        let layout = PreviewLayout::compute(area, compact, show_info, agent_info_height(instance))
            .with_recovery(recovery);
        if let (Some(area), Some(recovery)) = (layout.recovery, recovery) {
            render_session_recovery(frame, area, recovery, recovery_current, theme);
        }
        if let Some(info_area) = layout.info {
            Self::render_info(frame, info_area, instance, theme, idle_decay_window);
        }
        Self::render_output_cached(
            frame,
            layout.output,
            layout.banner,
            cached_output,
            scroll_offset,
            theme,
        );
    }

    pub(crate) fn render_info(
        frame: &mut Frame,
        area: Rect,
        instance: &Instance,
        theme: &Theme,
        idle_decay_window: Duration,
    ) {
        let mut info_lines = Vec::new();

        // Profile and Tool on the same row to save vertical space
        let mut profile_tool_spans = Vec::new();
        if !instance.source_profile.is_empty() {
            profile_tool_spans.push(Span::styled("Profile: ", Style::default().fg(theme.dimmed)));
            profile_tool_spans.push(Span::styled(
                &instance.source_profile,
                Style::default().fg(theme.accent),
            ));
            profile_tool_spans.push(Span::raw("  "));
        }
        profile_tool_spans.push(Span::styled("Tool: ", Style::default().fg(theme.dimmed)));
        profile_tool_spans.push(Span::styled(
            &instance.tool,
            Style::default().fg(theme.accent),
        ));
        info_lines.push(Line::from(profile_tool_spans));

        info_lines.extend([
            Line::from(vec![
                Span::styled("Path:    ", Style::default().fg(theme.dimmed)),
                Span::styled(
                    shorten_path(&instance.project_path),
                    Style::default().fg(theme.text),
                ),
            ]),
            Line::from(vec![
                Span::styled("Status:  ", Style::default().fg(theme.dimmed)),
                {
                    // A dormant (idle-reaped, resumable) structured worker
                    // reads "Dormant" in dim amber, distinct from a deliberate
                    // Stop or a live Idle. See #2250.
                    let (label, color) = if instance.is_shown_dormant() {
                        ("Dormant".to_string(), theme.dormant())
                    } else {
                        (
                            format!("{:?}", instance.status),
                            match instance.status {
                                crate::session::Status::Running => theme.running,
                                crate::session::Status::Waiting => theme.waiting,
                                crate::session::Status::Idle => {
                                    theme.idle_color_at_age(instance.idle_age(), idle_decay_window)
                                }
                                crate::session::Status::Unknown => theme.waiting,
                                crate::session::Status::Stopped => theme.dimmed,
                                crate::session::Status::Error => theme.error,
                                crate::session::Status::Starting => theme.dimmed,
                                crate::session::Status::Deleting => theme.waiting,
                                crate::session::Status::Creating => theme.accent,
                            },
                        )
                    };
                    Span::styled(label, Style::default().fg(color))
                },
            ]),
        ]);

        // Add sandbox information if present
        if let Some(sandbox) = &instance.sandbox_info {
            if sandbox.enabled {
                info_lines.push(Line::from(vec![
                    Span::styled("Sandbox: ", Style::default().fg(theme.dimmed)),
                    Span::styled(&sandbox.container_name, Style::default().fg(theme.sandbox)),
                ]));
            }
        }

        // Add worktree information if present
        if let Some(wt_info) = &instance.worktree_info {
            info_lines.push(Line::from(""));
            info_lines.push(Line::from(vec![
                Span::styled("─", Style::default().fg(theme.border)),
                Span::styled(" Worktree ", Style::default().fg(theme.dimmed)),
                Span::styled("─", Style::default().fg(theme.border)),
            ]));
            info_lines.push(Line::from(vec![
                Span::styled("Branch:  ", Style::default().fg(theme.dimmed)),
                Span::styled(&wt_info.branch, Style::default().fg(theme.branch)),
            ]));
            info_lines.push(Line::from(vec![
                Span::styled("Main:    ", Style::default().fg(theme.dimmed)),
                Span::styled(
                    shorten_path(&wt_info.main_repo_path),
                    Style::default().fg(theme.text),
                ),
            ]));
            if let Some(base) = wt_info.base_branch.as_deref() {
                info_lines.push(Line::from(vec![
                    Span::styled("Base:    ", Style::default().fg(theme.dimmed)),
                    Span::styled(base, Style::default().fg(theme.branch)),
                ]));
            }
        }

        let paragraph = Paragraph::new(info_lines);
        frame.render_widget(paragraph, area);
    }

    fn render_output_cached(
        frame: &mut Frame,
        output: Rect,
        banner: Option<Rect>,
        cached_output: CachedPreview<'_>,
        scroll_offset: u16,
        theme: &Theme,
    ) {
        let visible_height = output.height as usize;
        let parsed_output = cached_output.text;
        let line_count = parsed_output.map_or(0, |t| t.lines.len());

        // The inner ` Output ` banner is drawn only when `PreviewLayout` gave a
        // banner row; otherwise the body claims the freed row.
        if let Some(banner) = banner {
            let mut block = Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(theme.border))
                .title(" Output ")
                .title_style(Style::default().fg(theme.dimmed));
            if let Some(indicator) =
                format_scroll_indicator(line_count, visible_height, scroll_offset)
            {
                block = block.title_top(
                    Line::from(indicator)
                        .right_aligned()
                        .style(Style::default().fg(theme.dimmed)),
                );
            }
            frame.render_widget(block, banner_block_area(output, banner));
        }
        let inner = output;

        if let Some(output_text) = parsed_output {
            render_scrolled_output(
                frame,
                inner,
                output_text,
                line_count,
                visible_height,
                scroll_offset,
                Style::default().fg(theme.text),
            );
        } else if !cached_output.pending {
            let hint = Paragraph::new("No output available")
                .style(Style::default().fg(theme.dimmed))
                .alignment(Alignment::Center);
            frame.render_widget(hint, inner);
        }
    }
}

pub(crate) fn render_session_recovery(
    frame: &mut Frame,
    area: Rect,
    recovery: &crate::session::SessionRecovery,
    current: bool,
    theme: &Theme,
) {
    let mut lines = vec![Line::styled(
        recovery.diagnostic.as_str(),
        Style::default().fg(theme.error),
    )];
    if current {
        lines.push(Line::from(recovery.runtime.description()));
    } else {
        lines.push(Line::from(
            "Current runtime observation unavailable; saved diagnostic only.",
        ));
    }
    if let Some(evidence) = recovery.evidence {
        let scope = match evidence.blocking_scope {
            Some(crate::session::ErrorBlockingScope::Operation) => "operation",
            Some(crate::session::ErrorBlockingScope::Runtime) => "runtime",
            None => "unknown",
        };
        lines.push(Line::from(format!(
            "Operation: {:?}; blocking scope: {scope}",
            evidence.operation
        )));
    }
    if current && recovery.work_in_progress {
        lines.push(Line::from("Agent work ongoing; no concurrent AoE retry."));
    }
    if let Some(uncertainty) = recovery.uncertainty.as_deref() {
        lines.push(Line::from(uncertainty));
    }
    lines.push(Line::from(recovery.guidance.as_ref()));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

/// The output banner spans diagnostics and the visible output body.
fn banner_block_area(output: Rect, banner: Rect) -> Rect {
    Rect {
        x: output.x,
        y: banner.y,
        width: output.width,
        height: output.bottom().saturating_sub(banner.y),
    }
}

/// Pick the row offset passed to `Paragraph::scroll`. Zero user offset shows
/// the bottom of the cached pane (live-follow). A positive offset scrolls the
/// same number of lines back, saturating at the top of the capture.
///
/// Exposed at crate visibility so the preview drag-select code can map a
/// screen row to the absolute content line under it: the value returned here
/// is the index of the parsed-text line painted on the output pane's top row,
/// so `first_line + (screen_row - pane.y)` is the line beneath any cell.
pub(crate) fn compute_scroll(line_count: usize, visible_height: usize, user_offset: u16) -> u16 {
    if line_count <= visible_height {
        return 0;
    }
    let bottom = (line_count - visible_height) as u16;
    bottom.saturating_sub(user_offset)
}

/// The half-open range of line indices `[top, end)` that a `visible_height`
/// viewport shows at `scroll_offset` into a `line_count`-line snapshot. Pure so
/// the slice math is unit-tested without a `Frame`.
pub(crate) fn visible_line_range(
    line_count: usize,
    visible_height: usize,
    scroll_offset: u16,
) -> (usize, usize) {
    let top = (compute_scroll(line_count, visible_height, scroll_offset) as usize).min(line_count);
    let end = top.saturating_add(visible_height).min(line_count);
    (top, end)
}

/// Render only the visible window of `text` into `area`.
///
/// `Paragraph::new(text).scroll((n, 0))` clones and lays out the WHOLE parsed
/// `Text` every frame, so a deep frozen snapshot (the reading capture can run to
/// thousands of lines) made a fast wheel flick stutter: each frame paid an
/// O(total-lines) clone plus layout, and at a high event rate the renders
/// couldn't keep up. Slicing to just the `visible_height` rows at the current
/// offset first keeps every frame O(visible), so scroll cost is flat no matter
/// how much scrollback is held. Rendered at scroll 0 because the slice already
/// starts at the top visible row.
fn render_scrolled_output(
    frame: &mut Frame,
    area: Rect,
    text: &Text<'static>,
    line_count: usize,
    visible_height: usize,
    scroll_offset: u16,
    style: Style,
) {
    let (top, end) = visible_line_range(line_count, visible_height, scroll_offset);
    let visible: Vec<Line<'static>> = text.lines[top..end].to_vec();
    frame.render_widget(Paragraph::new(Text::from(visible)).style(style), area);
}

/// Render a tmux-style ` [offset/max] ` indicator when the user has scrolled
/// back. Returns `None` while live-following or when the content fits in view.
pub fn format_scroll_indicator(
    line_count: usize,
    visible_height: usize,
    user_offset: u16,
) -> Option<String> {
    if user_offset == 0 || line_count <= visible_height {
        return None;
    }
    let max_offset = (line_count - visible_height) as u16;
    let clamped = user_offset.min(max_offset);
    Some(format!(" [{}/{}] ", clamped, max_offset))
}

/// Parse a captured ANSI string into a ratatui `Text`.
///
/// Visible at the module level so `PreviewCache::ensure_parsed` can
/// call it from `src/tui/home/preview.rs` to drive the cache.
///
/// OSC 8 is stripped rather than carried: `ansi-to-tui` drops the visible text
/// around an ST-terminated OSC (#1181), and a ratatui cell has no attribute to
/// hold a hyperlink target anyway. The targets are kept beside the text in
/// `PreviewCache::links` and re-anchored by `crate::tui::links`.
pub fn parse_output_text(content: &str) -> Text<'static> {
    let cleaned = crate::tmux::utils::strip_osc_st(content);
    cleaned.into_text().unwrap_or_else(|_| Text::from(cleaned))
}

fn shorten_path(path: &str) -> String {
    let path_buf = std::path::PathBuf::from(path);

    if let Some(home) = dirs::home_dir() {
        if let (Ok(canonical_path), Ok(canonical_home)) =
            (path_buf.canonicalize(), home.canonicalize())
        {
            return crate::util::collapse_home(
                &canonical_path.to_string_lossy(),
                &canonical_home.to_string_lossy(),
            );
        }
        return crate::util::collapse_home(path, &home.to_string_lossy());
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_diagnostic_does_not_replace_live_agent_output() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut instance = Instance::new("agent", "/tmp/agent");
        instance.status = crate::session::Status::Error;
        instance.last_error.set("PROVIDER_OPERATION_FAILED");
        let recovery = crate::session::SessionRecovery {
            reason: crate::session::SessionRecoveryReason::OperationFailed,
            diagnostic: "PROVIDER_OPERATION_FAILED".into(),
            evidence: None,
            runtime: crate::session::RuntimeEvidence::PaneAlive,
            work_in_progress: true,
            uncertainty: None,
            guidance: "Observe ongoing Agent work.".into(),
            actions: crate::session::RecoveryActions::default(),
            expected: "selection".into(),
            observe_expected: None,
        };
        let output = Text::from("VISIBLE_NATIVE_OUTPUT");
        for height in [5, 24] {
            let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
            terminal
                .draw(|frame| {
                    Preview::render_with_cache(
                        frame,
                        frame.area(),
                        &instance,
                        Some(&recovery),
                        true,
                        CachedPreview::new(Some(&output), false),
                        0,
                        &Theme::default(),
                        Duration::ZERO,
                        true,
                        false,
                    );
                })
                .unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(screen.contains("PROVIDER_OPERATION_FAILED"), "{screen}");
            assert!(screen.contains("VISIBLE_NATIVE_OUTPUT"), "{screen}");
        }
    }

    /// Pins `$HOME` so the read inside `shorten_path` cannot see a value another
    /// test set. `isolate_home` holds the process-global env lock for the guard's
    /// lifetime and restores `$HOME` on Drop, before the tempdir is deleted.
    #[test]
    #[serial_test::serial]
    fn shorten_path_abbreviates_home() {
        let home = tempfile::TempDir::new().expect("temp home");
        let _home = crate::session::test_support::isolate_home(home.path());
        let home_str = home.path().to_str().expect("utf-8 temp home");

        for (case, path, expect) in [
            (
                "a path under home",
                format!("{home_str}/projects/myapp"),
                "~/projects/myapp",
            ),
            ("home itself", home_str.to_string(), "~"),
            // A sibling whose name merely starts with the home path.
            (
                "a similar prefix",
                format!("{home_str}extra/not/home"),
                &*format!("{home_str}extra/not/home"),
            ),
            (
                "a trailing slash",
                format!("{home_str}/projects/"),
                "~/projects/",
            ),
        ] {
            assert_eq!(shorten_path(&path), expect, "{case}");
        }
    }

    #[test]
    fn test_shorten_path_empty() {
        let path = "";
        let shortened = shorten_path(path);
        assert_eq!(shortened, "");
    }

    // Single source of truth for the preview split, pinning the row arithmetic
    // that #1521 / #1570 / #1604 each got wrong in a different derivation.
    fn rect(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect {
            x,
            y,
            width: w,
            height: h,
        }
    }

    #[test]
    fn layout_hidden_info_gives_output_the_whole_area() {
        // Header toggled off (or compact): no header, no banner, output == area.
        let area = rect(0, 0, 80, 40);
        let l = PreviewLayout::compute(area, false, false, 7);
        assert_eq!(l.info, None);
        assert_eq!(l.banner, None);
        assert_eq!(l.output, area);
        // Compact forces the same regardless of the toggle.
        assert_eq!(PreviewLayout::compute(area, true, true, 7).output, area);
    }

    #[test]
    fn layout_shown_info_carves_header_plus_banner_once() {
        let area = rect(2, 3, 80, 40);
        let l = PreviewLayout::compute(area, false, true, 7);
        // Header: top 7 rows.
        assert_eq!(l.info, Some(rect(2, 3, 80, 7)));
        // Banner: the single row just below the header.
        assert_eq!(l.banner, Some(rect(2, 3 + 7, 80, 1)));
        // Output: the rest, shifted down by header + banner (7 + 1).
        assert_eq!(l.output, rect(2, 3 + 8, 80, 40 - 8));
        // The banner block spans banner + output so its inner == output.
        let block_area = banner_block_area(l.output, l.banner.unwrap());
        assert_eq!(block_area, rect(2, 3 + 7, 80, 40 - 8 + 1));
    }

    #[test]
    fn layout_clamps_when_pane_shorter_than_chrome() {
        // Pane shorter than header + banner: output clamps to zero height and
        // never underflows (the old panic-on-subtraction case).
        let area = rect(0, 0, 80, 3);
        let l = PreviewLayout::compute(area, false, true, 4);
        assert_eq!(l.output.height, 0);
        assert!(l.output.y <= area.y + area.height);
    }

    // End to end: a captured screen exactly as tall as the banner-less output,
    // live-following. Scroll must be 0 so the top row stays on screen (#1604).
    #[test]
    fn full_height_capture_does_not_scroll_when_banner_hidden() {
        let area = rect(0, 0, 80, 40);
        let l = PreviewLayout::compute(area, false, false, 7);
        let visible = l.output.height as usize;
        assert_eq!(visible, 40);
        assert_eq!(compute_scroll(visible, visible, 0), 0);
    }

    #[test]
    fn compute_scroll_live_follow_when_content_fits() {
        assert_eq!(compute_scroll(5, 10, 0), 0);
        assert_eq!(compute_scroll(5, 10, 20), 0);
    }

    #[test]
    fn compute_scroll_sticks_to_bottom_with_zero_offset() {
        assert_eq!(compute_scroll(100, 20, 0), 80);
    }

    #[test]
    fn compute_scroll_walks_back_by_offset() {
        assert_eq!(compute_scroll(100, 20, 15), 65);
    }

    #[test]
    fn compute_scroll_saturates_at_top() {
        assert_eq!(compute_scroll(100, 20, 500), 0);
    }

    #[test]
    fn visible_line_range_slices_only_the_viewport() {
        // Content fits: the whole snapshot is the window.
        assert_eq!(visible_line_range(5, 10, 0), (0, 5));
        // Live edge (offset 0): the last `visible_height` lines.
        assert_eq!(visible_line_range(100, 20, 0), (80, 100));
        // Walked back 15: window slides up by 15, still 20 rows tall.
        assert_eq!(visible_line_range(100, 20, 15), (65, 85));
        // Saturated past the top: pinned to the first 20 rows, never negative.
        assert_eq!(visible_line_range(100, 20, 500), (0, 20));
    }

    #[test]
    fn scroll_indicator_hidden_when_live() {
        assert_eq!(format_scroll_indicator(100, 20, 0), None);
    }

    #[test]
    fn scroll_indicator_hidden_when_content_fits() {
        assert_eq!(format_scroll_indicator(10, 20, 5), None);
    }

    #[test]
    fn scroll_indicator_reports_position_and_max() {
        assert_eq!(
            format_scroll_indicator(100, 20, 15),
            Some(" [15/80] ".to_string())
        );
    }

    #[test]
    fn scroll_indicator_clamps_to_max() {
        assert_eq!(
            format_scroll_indicator(100, 20, 500),
            Some(" [80/80] ".to_string())
        );
    }

    // `agent_info_height` drives both the preview layout split and the live-send
    // worker geometry, so each branch of the formula gets a case: a one-row drift
    // brings the shifted-preview bug back.
    mod agent_info_height {
        use super::super::agent_info_height;
        use crate::session::{Instance, SandboxInfo, WorktreeInfo};
        use crate::time::Timestamp;

        fn worktree(base_branch: Option<&str>) -> WorktreeInfo {
            WorktreeInfo {
                branch: "feature/x".into(),
                main_repo_path: "/repo".into(),
                managed_by_aoe: true,
                created_at: Timestamp::now(),
                base_branch: base_branch.map(str::to_string),
            }
        }

        fn enabled_sandbox() -> SandboxInfo {
            SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "img".into(),
                container_name: "ctr".into(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            }
        }

        #[test]
        fn plain_session_is_three_rows() {
            let inst = Instance::new("plain", "/tmp/plain");
            assert_eq!(agent_info_height(&inst), 3);
        }

        #[test]
        fn sandboxed_adds_one_row() {
            let mut inst = Instance::new("sandboxed", "/tmp/sandboxed");
            inst.sandbox_info = Some(enabled_sandbox());
            assert_eq!(agent_info_height(&inst), 4);
        }

        #[test]
        fn worktree_without_base_branch_adds_four_rows() {
            let mut inst = Instance::new("wt", "/tmp/wt");
            inst.worktree_info = Some(worktree(None));
            assert_eq!(agent_info_height(&inst), 3 + 4);
        }

        #[test]
        fn worktree_with_base_branch_adds_five_rows() {
            let mut inst = Instance::new("wt-base", "/tmp/wt-base");
            inst.worktree_info = Some(worktree(Some("main")));
            assert_eq!(agent_info_height(&inst), 3 + 4 + 1);
        }

        #[test]
        fn sandboxed_plus_worktree_with_base_branch_is_max() {
            let mut inst = Instance::new("both", "/tmp/both");
            inst.sandbox_info = Some(enabled_sandbox());
            inst.worktree_info = Some(worktree(Some("main")));
            assert_eq!(agent_info_height(&inst), 3 + 1 + 4 + 1);
        }

        #[test]
        fn disabled_sandbox_does_not_count() {
            let mut inst = Instance::new("disabled", "/tmp/disabled");
            let mut sandbox = enabled_sandbox();
            sandbox.enabled = false;
            inst.sandbox_info = Some(sandbox);
            assert_eq!(agent_info_height(&inst), 3);
        }
    }

    // Terminal-view counterpart of `agent_info_height`, guarding the same drift:
    // the live-send resize sizes the pane to `inner - terminal_info_height - 1`.
    mod terminal_info_height {
        use super::super::terminal_info_height;
        use crate::session::{Instance, SandboxInfo, WorktreeInfo};
        use crate::time::Timestamp;

        fn enabled_sandbox() -> SandboxInfo {
            SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "img".into(),
                container_name: "ctr".into(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            }
        }

        #[test]
        fn plain_session_is_three_rows() {
            let inst = Instance::new("plain", "/tmp/plain");
            assert_eq!(terminal_info_height(&inst), 3);
        }

        #[test]
        fn sandboxed_adds_one_row() {
            let mut inst = Instance::new("sandboxed", "/tmp/sandboxed");
            inst.sandbox_info = Some(enabled_sandbox());
            assert_eq!(terminal_info_height(&inst), 4);
        }

        #[test]
        fn disabled_sandbox_does_not_count() {
            let mut inst = Instance::new("disabled", "/tmp/disabled");
            let mut sandbox = enabled_sandbox();
            sandbox.enabled = false;
            inst.sandbox_info = Some(sandbox);
            assert_eq!(terminal_info_height(&inst), 3);
        }

        #[test]
        fn worktree_info_does_not_count() {
            // Worktree info is an Agent-view-only block; the terminal
            // view doesn't render it, so the height stays at 3.
            let mut inst = Instance::new("wt", "/tmp/wt");
            inst.worktree_info = Some(WorktreeInfo {
                branch: "feature/x".into(),
                main_repo_path: "/repo".into(),
                managed_by_aoe: true,
                created_at: Timestamp::now(),
                base_branch: Some("main".into()),
            });
            assert_eq!(terminal_info_height(&inst), 3);
        }
    }

    /// Rows of a rendered terminal preview, for the hint assertions below.
    fn terminal_preview_rows(
        presence: crate::session::PanePresence,
        pending: bool,
        activate_key: &str,
    ) -> Vec<String> {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let theme = crate::tui::styles::load_theme("empire");
        let instance = Instance::new("pane", "/tmp/pane");
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| {
                Preview::render_terminal_preview(
                    frame,
                    frame.area(),
                    &instance,
                    presence,
                    CachedPreview::new(None, pending),
                    0,
                    &theme,
                    false,
                    false,
                    activate_key,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn empty_preview_hint_waits_for_the_first_frame() {
        let hint = |pending| {
            terminal_preview_rows(crate::session::PanePresence::Alive, pending, "Enter")
                .iter()
                .any(|row| row.contains("No output available"))
        };
        assert!(
            hint(false),
            "an empty frame for the displayed session paints the hint"
        );
        assert!(
            !hint(true),
            "no frame yet for the displayed session paints nothing"
        );
    }

    /// Absent and exited panes name the effective activation key, or drop the prompt when
    /// activation is unbound.
    #[test]
    fn pane_hints_name_the_activation_key() {
        use crate::session::PanePresence::{Absent, Dead};
        let cases = [
            (Absent, "Enter", "Press Enter to start terminal"),
            (Absent, "Ctrl+Enter", "Press Ctrl+Enter to start terminal"),
            (Absent, "", "Terminal not started"),
            (
                Dead,
                "Ctrl+Enter",
                "Terminal exited; press Ctrl+Enter to restart",
            ),
            (Dead, "", "Terminal exited"),
        ];
        for (presence, key, want) in cases {
            let rows = terminal_preview_rows(presence, false, key);
            assert!(
                rows.iter().any(|row| row.trim() == want),
                "{presence:?} {key:?}: {rows:?}"
            );
        }
    }
}
