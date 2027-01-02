//! Compact system-health strip and its read-only preview view.
//!
//! The readout row sheds gracefully as width shrinks: the used/total detail
//! drops before the counts, and below that only the percent remains.

use ratatui::prelude::*;
use ratatui::widgets::*;
use unicode_width::UnicodeWidthStr;

use crate::process::metrics::{
    pressure_band, AgentMetric, MemorySample, MetricsSnapshot, PressureBand,
};
use crate::process::usage::{format_cost, CostWindow, UsageCost};
use crate::tui::components::truncate_to_width;
use crate::tui::styles::Theme;

const HEALTH_FIXED_ROWS: u16 = 7;
const AGENT_TABLE_HEADER_ROWS: u16 = 1;
/// Display widths of the fixed metric block on the agent table, identical on
/// the header and on each row. The name column takes what is left, so both
/// lines must derive it the same way or the columns drift apart.
const AGENT_METRICS_WIDTH_NO_COST: usize = 24;
const MIN_AGENT_NAME_WIDTH: usize = 8;

pub(crate) fn agent_table_visible_rows(preview_height: u16) -> usize {
    preview_height
        .saturating_sub(2)
        .saturating_sub(HEALTH_FIXED_ROWS)
        .saturating_sub(AGENT_TABLE_HEADER_ROWS) as usize
}

/// Gutter between the pane border and its contents, widening with the pane: the
/// name column stretches, so a wide pane otherwise reads as pinned to its edges,
/// while a narrow one needs the width more than the gutter. `width` is the outer
/// pane width, borders included.
fn health_padding(width: u16) -> u16 {
    match width {
        0..=47 => 1,
        48..=79 => 2,
        _ => 3,
    }
}

fn formatted_agent_cost(agent: &AgentMetric) -> String {
    let Some(usage) = &agent.usage else {
        return "?".to_string();
    };
    if !usage.costs.is_empty() {
        return formatted_costs(&usage.costs);
    }
    usage
        .cost
        .as_ref()
        .map_or_else(|| "?".to_string(), format_cost)
}

fn formatted_costs(costs: &[UsageCost]) -> String {
    if costs.is_empty() {
        return "?".to_string();
    }
    costs.iter().map(format_cost).collect::<Vec<_>>().join(", ")
}

fn cost_column_width(agents: &[AgentMetric]) -> usize {
    agents
        .iter()
        .map(|agent| formatted_agent_cost(agent).width())
        .chain(std::iter::once("Cost".width()))
        .max()
        .unwrap_or(4)
}

fn metrics_width(show_cost: bool, cost_width: usize) -> usize {
    let base = AGENT_METRICS_WIDTH_NO_COST;
    if show_cost {
        base + 1 + cost_width
    } else {
        base
    }
}

fn show_cost_column(table_width: u16, cost_width: usize) -> bool {
    let minimum = MIN_AGENT_NAME_WIDTH + metrics_width(true, cost_width);
    (table_width as usize) >= minimum
}

fn agent_name_width(table_width: u16, show_cost: bool, cost_width: usize) -> usize {
    (table_width as usize)
        .saturating_sub(metrics_width(show_cost, cost_width))
        .max(MIN_AGENT_NAME_WIDTH)
}

/// Marker on a sandboxed row, matching the session list's `[container]` badge.
const CONTAINER_BADGE: &str = " [container]";

/// The name cell: the agent title, plus the container marker when the figures
/// come from a sandbox rather than a host process tree. The spans always total
/// `width`, so the metric columns stay under their headers.
fn agent_name_spans<'a>(agent: &AgentMetric, width: usize, theme: &Theme) -> Vec<Span<'a>> {
    // Below this the badge would crowd out the name; the row keeps its
    // numbers and just loses the marker.
    let show_badge = agent.sandboxed && width >= CONTAINER_BADGE.width() + 8;
    let title_width = if show_badge {
        width - CONTAINER_BADGE.width()
    } else {
        width
    };
    let mut spans = vec![Span::styled(
        format_agent_title(&agent.title, title_width),
        Style::default().fg(theme.text),
    )];
    if show_badge {
        spans.push(Span::styled(
            CONTAINER_BADGE,
            Style::default().fg(theme.sandbox),
        ));
    }
    spans
}

/// The fixed-width CPU / Mem / Procs / Cost block of an agent row. A figure the
/// sampler has no reading for prints "?" rather than a zero, which would read
/// as a measured idle; an unreported cost prints "?", never "$0".
fn agent_metrics_cell(agent: &AgentMetric, cost_width: Option<usize>) -> String {
    let cpu = agent
        .cpu_fraction
        .map_or_else(|| "?".to_string(), |v| format!("{:.1}%", v * 100.0));
    let mem = agent
        .rss_bytes
        .map_or_else(|| "?".to_string(), format_bytes);
    let procs = agent
        .procs
        .map_or_else(|| "?".to_string(), |procs| procs.to_string());
    let Some(cost_width) = cost_width else {
        return format!(" {cpu:>6} {mem:>9} {procs:>6}");
    };
    let cost = formatted_agent_cost(agent);
    let padding = " ".repeat(cost_width.saturating_sub(cost.width()));
    format!(" {cpu:>6} {mem:>9} {procs:>6} {padding}{cost}")
}

fn format_agent_title(title: &str, width: usize) -> String {
    let title = truncate_to_width(title, width);
    let padding = width.saturating_sub(super::text::rendered_width(&title));
    format!("{title}{}", " ".repeat(padding))
}

fn band_color(theme: &Theme, band: PressureBand) -> Color {
    match band {
        PressureBand::Ok => theme.running,
        PressureBand::Warn => theme.waiting,
        PressureBand::Critical => theme.error,
    }
}

/// Compact binary-unit byte string: `22.7G`, `9.9G`, `512M`, `1K`, `512B`.
/// GiB keeps one decimal but drops a whole `.0`; smaller units round to a whole
/// number. Integer math throughout so the rounding is exact.
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    if bytes >= GIB {
        // Tenths of a GiB, rounded, so 32 GiB reads "32G" and 22.7 GiB "22.7G".
        let tenths = (bytes as u128 * 10 + GIB as u128 / 2) / GIB as u128;
        if tenths.is_multiple_of(10) {
            format!("{}G", tenths / 10)
        } else {
            format!("{}.{}G", tenths / 10, tenths % 10)
        }
    } else if bytes >= MIB {
        format!("{}M", (bytes + MIB / 2) / MIB)
    } else if bytes >= KIB {
        format!("{}K", (bytes + KIB / 2) / KIB)
    } else {
        format!("{}B", bytes)
    }
}

/// Render the single-row current-state strip into `area`.
pub fn render(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    snapshot: &MetricsSnapshot,
    hovered: bool,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let mem = &snapshot.memory;
    let band = pressure_band(mem);
    let color = band_color(theme, band);

    let style = if hovered {
        Style::default().bg(theme.selection)
    } else {
        Style::default()
    };
    frame.render_widget(
        Paragraph::new(readout_line(
            theme,
            color,
            mem,
            snapshot,
            area.width as usize,
            hovered,
        ))
        .style(style),
        area,
    );
}

/// Build the compact CPU and memory readout, adding agent counts when width
/// permits. A chevron makes the drill-down action visible without consuming a
/// permanent keybinding.
fn readout_line<'a>(
    theme: &Theme,
    color: Color,
    mem: &MemorySample,
    snapshot: &MetricsSnapshot,
    avail: usize,
    hovered: bool,
) -> Line<'a> {
    let cpu = snapshot
        .system
        .cpu_fraction
        .map(|value| format!("CPU {}%", (value * 100.0).round() as u32))
        .unwrap_or_else(|| "CPU ?".to_string());
    let memory = if mem.total_bytes > 0 {
        format!("Mem {}%", (mem.used_fraction() * 100.0).round() as u32)
    } else {
        "Mem ?".to_string()
    };
    let cost = format!(
        "Cost {}/{}",
        formatted_costs(&snapshot.cost_totals),
        snapshot.cost_window.as_str()
    );
    let counts = format!(
        "{} agents · {} procs",
        snapshot.counts.agents, snapshot.counts.procs
    );
    let separator = " · ";
    let detail_separator = "  │  ";
    let affordance = "  ›";
    let primary_width =
        1 + cpu.width() + separator.width() + memory.width() + separator.width() + cost.width();
    let full_width = primary_width + detail_separator.width() + counts.width() + affordance.width();
    let affordance_color = if hovered { theme.title } else { theme.hint };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(cpu, Style::default().fg(theme.text).bold()),
        Span::styled(separator, Style::default().fg(theme.dimmed)),
        Span::styled(memory, Style::default().fg(color).bold()),
        Span::styled(separator, Style::default().fg(theme.dimmed)),
        Span::styled(cost, Style::default().fg(theme.text)),
    ];
    if full_width <= avail {
        spans.extend([
            Span::styled(detail_separator, Style::default().fg(theme.dimmed)),
            Span::styled(counts, Style::default().fg(theme.dimmed)),
        ]);
    }
    if primary_width + affordance.width() <= avail {
        spans.push(Span::styled(
            affordance,
            Style::default().fg(affordance_color).bold(),
        ));
    }
    Line::from(spans)
}

/// Read-only system-health detail rendered in the ordinary preview pane.
pub fn render_system_health(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    snapshot: &MetricsSnapshot,
    scroll: usize,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.border))
        .title(Span::styled(
            " System Health ",
            Style::default().fg(theme.title).bold(),
        ))
        .padding(Padding::horizontal(health_padding(area.width)));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let cpu = snapshot
        .system
        .cpu_fraction
        .map(|v| format!("{:>3}%", (v * 100.0).round() as u32))
        .unwrap_or_else(|| "  ?%".into());
    let memory = if snapshot.memory.total_bytes > 0 {
        format!(
            "{:>3}%",
            (snapshot.memory.used_fraction() * 100.0).round() as u32
        )
    } else {
        "  ?%".into()
    };
    let load = snapshot
        .system
        .load_average
        .map(|v| format!("{:.2} / {:.2} / {:.2}", v[0], v[1], v[2]))
        .unwrap_or_else(|| "? / ? / ?".into());
    let swap = if snapshot.system.swap_total_bytes > 0 {
        format!(
            "{} / {}",
            format_bytes(snapshot.system.swap_used_bytes),
            format_bytes(snapshot.system.swap_total_bytes)
        )
    } else {
        "none".into()
    };

    let rows = Layout::vertical([Constraint::Length(7), Constraint::Min(0)]).split(inner);
    let band = pressure_band(&snapshot.memory);
    let severity = band.as_str().to_ascii_uppercase();
    let mut window_spans = vec![Span::styled("Window  ", Style::default().fg(theme.dimmed))];
    for (index, entry) in CostWindow::ALL.iter().enumerate() {
        if index > 0 {
            window_spans.push(Span::raw(" "));
        }
        let selected = *entry == snapshot.cost_window;
        let label = if selected {
            format!("[{}]", entry.as_str())
        } else {
            entry.as_str().to_string()
        };
        window_spans.push(if selected {
            Span::styled(label, Style::default().fg(theme.title).bold())
        } else {
            Span::raw(label)
        });
    }
    window_spans.push(Span::styled("  (1/2/3)", Style::default().fg(theme.dimmed)));
    let lines = vec![
        Line::from(vec![
            Span::styled("Status  ", Style::default().fg(theme.dimmed)),
            Span::styled(
                severity,
                Style::default().fg(band_color(theme, band)).bold(),
            ),
        ]),
        Line::from(vec![
            Span::styled("CPU     ", Style::default().fg(theme.dimmed)),
            Span::styled(cpu, Style::default().fg(theme.text)),
        ]),
        Line::from(vec![
            Span::styled("Memory  ", Style::default().fg(theme.dimmed)),
            Span::styled(memory, Style::default().fg(theme.text)),
            Span::raw("   "),
            Span::styled("Cost ", Style::default().fg(theme.dimmed)),
            Span::styled(
                formatted_costs(&snapshot.cost_totals),
                Style::default().fg(theme.text).bold(),
            ),
            Span::raw(format!(
                " ({})   {} / {}",
                snapshot.cost_window.as_str(),
                format_bytes(snapshot.memory.used_bytes()),
                format_bytes(snapshot.memory.total_bytes)
            )),
        ]),
        Line::from(window_spans),
        Line::from(vec![
            Span::styled("Load    ", Style::default().fg(theme.dimmed)),
            Span::raw(load),
        ]),
        Line::from(vec![
            Span::styled("Swap    ", Style::default().fg(theme.dimmed)),
            Span::raw(swap),
        ]),
        Line::from(vec![
            Span::styled("Agents  ", Style::default().fg(theme.dimmed)),
            Span::raw(format!(
                "{} running · {} processes",
                snapshot.counts.agents, snapshot.counts.procs
            )),
        ]),
    ];
    frame.render_widget(Paragraph::new(lines), rows[0]);

    let table_area = rows[1];
    if table_area.height == 0 {
        return;
    }
    if snapshot.agents.is_empty() {
        frame.render_widget(
            Paragraph::new("No running AoE agents").style(Style::default().fg(theme.dimmed)),
            table_area,
        );
        return;
    }
    let cost_width = cost_column_width(&snapshot.agents);
    let show_cost = show_cost_column(table_area.width, cost_width);
    let name_width = agent_name_width(table_area.width, show_cost, cost_width);
    let metrics_header = if show_cost {
        format!(
            "{:>7} {:>9} {:>6} {:>cost_width$}",
            "CPU", "Mem", "Procs", "Cost"
        )
    } else {
        format!("{:>7} {:>9} {:>6}", "CPU", "Mem", "Procs")
    };
    let mut table_lines = vec![Line::from(vec![
        Span::styled(
            format!("{:<name_width$}", "Agent"),
            Style::default().fg(theme.hint).bold(),
        ),
        Span::styled(
            // "Mem", not "RSS": a sandboxed row reports the container's memory
            // usage, which is not a resident-set sum.
            metrics_header,
            Style::default().fg(theme.hint).bold(),
        ),
    ])];
    let visible = table_area.height.saturating_sub(1) as usize;
    for agent in snapshot.agents.iter().skip(scroll).take(visible) {
        let mut spans = agent_name_spans(agent, name_width, theme);
        spans.push(Span::raw(agent_metrics_cell(
            agent,
            show_cost.then_some(cost_width),
        )));
        table_lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(table_lines), table_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::metrics::AgentCounts;
    use crate::process::usage::{AgentUsage, UsageCost};
    use ratatui::backend::TestBackend;

    fn usage_snapshot(cost: UsageCost) -> MetricsSnapshot {
        MetricsSnapshot {
            memory: MemorySample {
                total_bytes: 16 << 30,
                available_bytes: 8 << 30,
                ..MemorySample::default()
            },
            counts: AgentCounts {
                agents: 1,
                procs: 2,
            },
            agents: vec![AgentMetric {
                id: "agent-1".into(),
                title: "costly-agent".into(),
                cpu_fraction: Some(0.1),
                rss_bytes: Some(1 << 30),
                procs: Some(2),
                sandboxed: false,
                usage: Some(AgentUsage {
                    tokens: Default::default(),
                    cost: Some(cost),
                    costs: Vec::new(),
                    model: None,
                    as_of: 0,
                    source: "acp".into(),
                }),
            }],
            ..MetricsSnapshot::default()
        }
    }

    fn usd(amount: f64) -> UsageCost {
        UsageCost {
            amount,
            currency: "USD".into(),
        }
    }

    fn render_snapshot(width: u16, height: u16, snapshot: &MetricsSnapshot) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render_system_health(frame, frame.area(), &Theme::default(), snapshot, 0))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                screen.push_str(buffer[(x, y)].symbol());
            }
            screen.push('\n');
        }
        screen
    }

    fn render_health(width: u16, height: u16, cost: UsageCost) -> String {
        render_snapshot(width, height, &usage_snapshot(cost))
    }

    #[test]
    fn system_health_hides_cost_when_the_formatted_values_cannot_fit() {
        let narrow = render_health(40, 14, usd(1.25));
        assert!(narrow.contains("costly-agent"));
        assert!(narrow.contains("CPU"));
        let row = narrow
            .lines()
            .find(|line| line.contains("costly-agent"))
            .unwrap();
        assert!(!row.contains('$'), "{row}");
    }

    #[test]
    fn system_health_shows_aggregate_cost_next_to_memory_and_the_window_selector() {
        let mut snapshot = usage_snapshot(usd(1.25));
        snapshot.cost_totals = vec![
            usd(3.50),
            UsageCost {
                amount: 100.0,
                currency: "JPY".into(),
            },
        ];
        snapshot.cost_window = CostWindow::Day;
        let screen = render_snapshot(72, 14, &snapshot);
        let memory = screen.lines().find(|line| line.contains("Memory")).unwrap();
        assert!(memory.contains("Cost $3.50, ¥100.00 (24h)"), "{memory}");
        assert!(screen.contains("[24h] 7d 30d"), "{screen}");
    }

    #[test]
    fn compact_readout_shows_aggregate_cost_next_to_memory() {
        let mut snapshot = usage_snapshot(usd(1.25));
        snapshot.cost_totals = vec![usd(3.50)];
        snapshot.cost_window = CostWindow::SevenDays;
        let line = readout_line(
            &Theme::default(),
            Color::Reset,
            &snapshot.memory,
            &snapshot,
            120,
            false,
        );
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("Mem 50% · Cost $3.50/7d"), "{text}");
        assert!(text.contains("1 agents · 2 procs"), "{text}");
    }

    #[test]
    fn system_health_shows_the_full_cost_when_it_fits() {
        let at_48 = render_health(48, 14, usd(1.25));
        assert!(at_48.contains("Cost"));
        assert!(at_48.contains("$1.25"));
    }

    #[test]
    fn system_health_pads_a_wide_currency_by_rendered_cells() {
        let cost = UsageCost {
            amount: 1.25,
            currency: "积分".into(),
        };
        let screen = render_health(60, 14, cost);
        assert!(screen.contains("1.25 积"), "{screen}");
        let row = screen
            .lines()
            .find(|line| line.contains("costly-agent"))
            .unwrap();
        assert!(row.contains("1.25 积"), "{row}");
    }

    #[test]
    fn system_health_sizes_the_cost_column_for_long_currencies() {
        let long = UsageCost {
            amount: 1000.25,
            currency: "credits".into(),
        };
        let wide = render_health(60, 14, long.clone());
        assert!(wide.contains("1000.25 credits"));
        let narrow = render_health(52, 14, long);
        assert!(!narrow.contains("credits"), "{narrow}");
        let row = narrow
            .lines()
            .find(|line| line.contains("costly-agent"))
            .unwrap();
        assert!(!row.contains("credits"), "{row}");
    }
}
