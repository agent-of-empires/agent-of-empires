//! Preview panel component

use std::time::Duration;

use ansi_to_tui::IntoText;
use ratatui::prelude::*;
use ratatui::widgets::*;

use crate::session::Instance;
use crate::tui::dialogs::wrap_to_width;
use crate::tui::session_state::StatusColor;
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

/// Agent info-header rows at `width` columns, shared by painting, scrolling, and pane sizing.
pub fn agent_info_height(instance: &Instance, width: u16) -> u16 {
    let base: u16 = 3; // profile+tool / path / status
    let sandbox_lines = sandbox_lines(instance, width).len() as u16;
    if let Some(wt) = instance.worktree_info.as_ref() {
        // blank + header + branch + main (+ optional base)
        let base_branch_line: u16 = if wt.base_branch.is_some() { 1 } else { 0 };
        base + sandbox_lines + 4 + base_branch_line
    } else {
        base + sandbox_lines
    }
}

/// Row count of the Terminal-view (and Tool-view) info header
/// (title / path / status, plus optional sandbox rows) for
/// `instance` at `width` columns.
///
/// Symmetric with [`agent_info_height`]: the live-send sync resize
/// against a terminal target needs the OUTPUT portion of the preview
/// pane, which is `inner.height - terminal_info_height(inst, width) - 1`
/// (info header + one row for the inner ` Terminal Output ` banner).
pub fn terminal_info_height(instance: &Instance, width: u16) -> u16 {
    let base: u16 = 3; // title / path / status
    base + sandbox_lines(instance, width).len() as u16
}

/// The container name, then why it runs its base image, wrapped to `width` columns.
fn sandbox_lines(instance: &Instance, width: u16) -> Vec<(&'static str, String)> {
    const IMAGE: &str = "Image:   ";
    let Some(sandbox) = instance.sandbox_info.as_ref().filter(|s| s.enabled) else {
        return Vec::new();
    };
    let mut lines = vec![("Sandbox: ", sandbox.container_name.clone())];
    // An archived or trashed Session can't recreate its container, as the text advises.
    let actionable = !instance.is_archived() && !instance.is_trashed();
    if instance.sandbox_image_building {
        lines.push((IMAGE, "Building the sandbox image".to_owned()));
    } else if let Some(error) = instance.sandbox_image_error.filter(|_| actionable) {
        // The floor keeps a sliver of a pane from filling up with one-word rows.
        let value_width = usize::from(width).saturating_sub(IMAGE.len()).max(20);
        let rows = wrap_to_width(error.user_text(), value_width);
        let labels = std::iter::once(IMAGE).chain(std::iter::repeat("         "));
        lines.extend(labels.zip(rows));
    }
    lines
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
    #[expect(
        clippy::too_many_arguments,
        reason = "The terminal pane needs its capture, visibility, and activation context together."
    )]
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
        let layout = PreviewLayout::compute(
            area,
            compact,
            show_info,
            terminal_info_height(instance, area.width),
        );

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
            for (label, value) in sandbox_lines(instance, area.width) {
                info_lines.push(Line::from(vec![
                    Span::styled(label, Style::default().fg(theme.dimmed)),
                    Span::styled(value, Style::default().fg(theme.sandbox)),
                ]));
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

    #[expect(
        clippy::too_many_arguments,
        reason = "The preview combines session metadata and cached output with independently chosen layout settings."
    )]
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
        let layout = PreviewLayout::compute(
            area,
            compact,
            show_info,
            agent_info_height(instance, area.width),
        )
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
                    let label = if instance.is_shown_dormant() {
                        "Dormant".to_string()
                    } else {
                        format!("{:?}", instance.status)
                    };
                    let color = StatusColor::of(instance, idle_decay_window).on(theme);
                    Span::styled(label, Style::default().fg(color))
                },
            ]),
        ]);

        // Add sandbox information if present
        for (label, value) in sandbox_lines(instance, area.width) {
            info_lines.push(Line::from(vec![
                Span::styled(label, Style::default().fg(theme.dimmed)),
                Span::styled(value, Style::default().fg(theme.sandbox)),
            ]));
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
pub(crate) fn render_scrolled_output(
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
}
