//! Full-page screens for each serve view state.

use std::time::Duration;

use ratatui::prelude::*;
use ratatui::widgets::*;

use crossterm::event::{KeyCode, KeyEvent};

use super::device::DeviceStep;
use super::{
    funnel_reset_applies, Flash, LinkChange, Logins, PendingConfirm, RestartEffect, ServeMode,
    ServeMouse, ServeView, ServeViewState, TransportStatus, TunnelTransport, Unasked, FLASH_TTL,
};
use crate::tui::components::hint_buttons::scan_spaced_hints;
use crate::tui::components::hover::paint_hover_bg;
use crate::tui::dialogs::centered_rect;
use crate::tui::styles::Theme;

/// Shown in place of the QR when the dashboard bundle is not embedded.
const API_ONLY_NOTICE: &str =
    "No dashboard bundle in this build: the URL serves the REST API only, and a browser gets a 404.";
const API_ONLY_ROWS: u16 = 2;

pub(super) fn render(view: &ServeView, frame: &mut Frame, area: Rect, theme: &Theme) {
    let mut mouse = view.mouse.borrow_mut();
    mouse.keys.clear();
    mouse.copies.clear();
    if view.stop_requested {
        render_starting(
            frame,
            area,
            theme,
            &mut mouse,
            ServeMode::Local,
            Duration::ZERO,
            true,
        );
        return;
    }
    if let Some(banner) = view
        .pending
        .as_ref()
        .and_then(|pending| pending.kind.banner())
    {
        render_pending(frame, area, theme, &mut mouse, " Checking... ", banner);
    } else {
        match &view.state {
            ServeViewState::ModePicker {
                selected,
                tunnel_available,
                local_available,
                flash,
            } => render_mode_picker(
                frame,
                area,
                theme,
                &mut mouse,
                (*selected, *local_available, *tunnel_available),
                &view.local_primary,
                notice_text(flash, &view.stop_note),
            ),
            ServeViewState::Confirm {
                selected,
                tailscale,
                cloudflare,
                flash,
            } => render_confirm(
                frame,
                area,
                theme,
                &mut mouse,
                *selected,
                (*tailscale, *cloudflare),
                notice_text(flash, &view.stop_note),
            ),
            ServeViewState::Checking { .. } => render_pending(
                frame,
                area,
                theme,
                &mut mouse,
                " Checking... ",
                "Looking for a running daemon",
            ),
            ServeViewState::Starting {
                mode, started_at, ..
            } => render_starting(
                frame,
                area,
                theme,
                &mut mouse,
                *mode,
                started_at.elapsed(),
                false,
            ),
            ServeViewState::Active {
                mode, urls, funnel, ..
            } => {
                render_active(view, frame, area, theme, &mut mouse);
                if view.show_help {
                    // Any click closes the overlay, so nothing beneath is a target.
                    mouse.keys.clear();
                    mouse.copies.clear();
                    let effect = RestartEffect::of(
                        *mode,
                        urls,
                        *funnel,
                        &view.restart_probe,
                        view.running_persists,
                    );
                    render_help_overlay(frame, area, theme, *mode, effect);
                }
            }
            ServeViewState::Error {
                message,
                mode,
                transport,
            } => render_error(
                frame,
                area,
                theme,
                &mut mouse,
                message,
                view.control_error.as_deref(),
                &error_keys(*mode, *transport, view.funnel_reset_armed.is_some()),
            ),
        }
    }
    if let Some(rect) = mouse.hover.current_in(&mouse.rects()) {
        paint_hover_bg(frame, rect, theme.selection);
    }
}

/// Record the hints drawn in `area` as click targets.
fn record_hints(frame: &mut Frame, mouse: &mut ServeMouse, area: Rect) {
    mouse
        .keys
        .extend(scan_spaced_hints(frame.buffer_mut(), area));
}

/// A card click selects it, and a second click on the selected card confirms.
fn card_key(selected: bool, select: KeyCode) -> KeyEvent {
    KeyEvent::from(if selected { KeyCode::Enter } else { select })
}

fn flash_text(flash: &Flash) -> &str {
    flash.as_ref().map_or("", |(m, _)| m.as_str())
}

/// A live flash, else the last stop's warning.
fn notice_text<'a>(flash: &'a Flash, stop_note: &'a Option<String>) -> &'a str {
    match flash_text(flash) {
        "" => stop_note.as_deref().unwrap_or_default(),
        flash => flash,
    }
}

fn render_notice(frame: &mut Frame, area: Rect, theme: &Theme, text: &str) {
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: true })
            .alignment(Alignment::Center)
            .style(Style::default().fg(theme.error).bold()),
        area,
    );
}

/// The view's name, matching the footer's web entry. A build without the dashboard bundle
/// serves the API only.
fn view_title() -> &'static str {
    if cfg!(feature = "web") {
        "Web dashboard"
    } else {
        "Remote API access"
    }
}

/// Clear `area`, draw a titled rounded border, and return the inner area.
fn render_page(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    border: Color,
    title_color: Color,
) -> Rect {
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border))
        .title(Line::styled(title, Style::default().fg(title_color).bold()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn centered_line(frame: &mut Frame, area: Rect, text: &str, style: Style) {
    frame.render_widget(
        Paragraph::new(Line::styled(text, style)).alignment(Alignment::Center),
        area,
    );
}

/// Draw a selectable card border and return its inner area and body text color.
fn render_card(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    title: &str,
    selected: bool,
    available: bool,
) -> (Rect, Color) {
    let (border, title_color, body) = match (selected, available) {
        (_, false) => (theme.dimmed, theme.dimmed, theme.dimmed),
        (true, true) => (theme.accent, theme.accent, theme.text),
        (false, true) => (theme.border, theme.title, theme.text),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border))
        .padding(Padding::horizontal(1))
        .title(Line::styled(
            format!(" {title} "),
            Style::default().fg(title_color).bold(),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    (inner, body)
}

/// Rows of a centered `width` x `height` card page: head, two cards, flash and keybinds.
fn card_page(
    inner: Rect,
    (width, height): (u16, u16),
    head: u16,
    min_cards: u16,
    notice: &str,
) -> (Rect, [Rect; 2], Rect, Rect) {
    // Reserve the same visual rows that the notice's wrapped Paragraph draws, including
    // long record paths and explicit line breaks, at the clamped content width.
    let notice_rows = notice
        .split('\n')
        .map(|line| {
            crate::tui::components::text::wrapped_line_count(
                &Line::raw(line),
                width.min(inner.width),
            )
        })
        .sum::<usize>()
        .max(1);
    let notice_rows = u16::try_from(notice_rows).unwrap_or(u16::MAX);
    let content = centered_rect(inner, width, height.saturating_add(notice_rows - 1));
    let [head_area, cards, flash, keys] = Layout::vertical([
        Constraint::Length(head),
        Constraint::Min(min_cards),
        Constraint::Length(notice_rows),
        Constraint::Length(1),
    ])
    .areas(content);
    let [left, _, right] = Layout::horizontal([
        Constraint::Percentage(50),
        Constraint::Length(1),
        Constraint::Percentage(50),
    ])
    .areas(cards);
    (head_area, [left, right], flash, keys)
}

fn render_mode_picker(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    mouse: &mut ServeMouse,
    (selected, local_available, tunnel_available): (ServeMode, bool, bool),
    local_primary: &str,
    flash: &str,
) {
    let title = format!(" {} ", view_title());
    let inner = render_page(frame, area, &title, theme.accent, theme.accent);
    // The head is the question plus a spacer row.
    let (question, [local, tunnel], flash_area, keys) = card_page(inner, (72, 13), 2, 7, flash);
    centered_line(
        frame,
        question,
        "How should this be reachable?",
        Style::default().fg(theme.title).bold(),
    );

    let tunnel_status = if tunnel_available {
        "reachable from your phone"
    } else {
        "no tunnel tool installed"
    };
    let cards = [
        (
            local,
            "Local network",
            ServeMode::Local,
            local_available,
            local_primary,
            ["Token auth, no passphrase.", "LAN + Tailscale. Instant."],
            "  (no non-loopback interface)",
        ),
        (
            tunnel,
            "Internet (HTTPS)",
            ServeMode::Tunnel,
            tunnel_available,
            tunnel_status,
            [
                "Token + passphrase (2FA).",
                "Pick transport on next screen.",
            ],
            "  (needs tailscale/cloudflared)",
        ),
    ];
    for (card_area, title, mode, available, headline, body_lines, unavailable_note) in cards {
        let select = match mode {
            ServeMode::Local => KeyCode::Left,
            ServeMode::Tunnel => KeyCode::Right,
        };
        mouse
            .keys
            .push((card_key(selected == mode, select), card_area));
        let (card_inner, body) =
            render_card(frame, card_area, theme, title, selected == mode, available);
        let headline_color = if available {
            theme.accent
        } else {
            theme.dimmed
        };
        let mut lines = vec![
            Line::from(""),
            Line::styled(headline, Style::default().fg(headline_color)),
            Line::from(""),
        ];
        lines.extend(body_lines.map(|l| Line::styled(l, Style::default().fg(body))));
        lines.push(if available {
            Line::from("")
        } else {
            Line::styled(unavailable_note, Style::default().fg(theme.dimmed))
        });
        frame.render_widget(Paragraph::new(lines), card_inner);
    }

    render_notice(frame, flash_area, theme, flash);
    centered_line(
        frame,
        keys,
        "[←/→] choose  [Enter] continue  [Esc] cancel",
        Style::default().fg(theme.dimmed),
    );
    record_hints(frame, mouse, keys);
}

fn render_confirm(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    mouse: &mut ServeMouse,
    selected: TunnelTransport,
    (tailscale, cloudflare): (TransportStatus, TransportStatus),
    flash: &str,
) {
    let inner = render_page(
        frame,
        area,
        " Expose to Internet? ",
        theme.accent,
        theme.accent,
    );
    let (head, [ts_area, cf_area], flash_area, keys) = card_page(inner, (88, 19), 7, 8, flash);
    let [risk_area, pick_area] =
        Layout::vertical([Constraint::Length(6), Constraint::Length(1)]).areas(head);

    let text = Style::default().fg(theme.text);
    let heading = Style::default().fg(theme.title).bold();
    let bullet = Style::default().fg(theme.running);
    let risk = vec![
        Line::styled(
            "Your sessions become reachable from anywhere over HTTPS.",
            text,
        ),
        Line::from(""),
        Line::styled("Two factors required to log in:", heading),
        Line::from(vec![
            Span::styled("  \u{2022} ", bullet),
            Span::styled("token (in the URL / QR code)", text),
        ]),
        Line::from(vec![
            Span::styled("  \u{2022} ", bullet),
            Span::styled("passphrase (typed on the login page)", text),
        ]),
        Line::styled(
            "Don't share screenshots with BOTH. Stop with [S] when done.",
            Style::default().fg(theme.dimmed),
        ),
    ];
    frame.render_widget(Paragraph::new(risk), risk_area);
    frame.render_widget(
        Paragraph::new(Line::styled("Pick a transport:", heading)),
        pick_area,
    );

    let cards = [
        (
            ts_area,
            "Tailscale Funnel",
            TunnelTransport::Tailscale,
            tailscale,
            [
                "Stable URL across restarts",
                "PWA-friendly on phones",
                "https://<host>.<tailnet>.ts.net",
            ],
            "Not installed (tailscale up)",
        ),
        (
            cf_area,
            "Cloudflare Tunnel",
            TunnelTransport::Cloudflare,
            cloudflare,
            [
                "Works anywhere",
                "URL rotates each restart",
                "Not PWA-friendly",
            ],
            "Not installed (needs cloudflared)",
        ),
    ];
    for (card_area, title, transport, status, body_lines, not_installed) in cards {
        let select = match transport {
            TunnelTransport::Tailscale => KeyCode::Left,
            TunnelTransport::Cloudflare => KeyCode::Right,
        };
        mouse
            .keys
            .push((card_key(selected == transport, select), card_area));
        // A timed-out provider is still selectable: its status line carries the warning.
        let ready = matches!(status, TransportStatus::Ready | TransportStatus::TimedOut);
        let (card_inner, body) =
            render_card(frame, card_area, theme, title, selected == transport, ready);
        let mut lines = vec![Line::from("")];
        lines.extend(body_lines.map(|l| Line::styled(l, Style::default().fg(body))));
        lines.push(Line::from(""));
        let (icon, status_text, status_style) = match status {
            TransportStatus::Ready => (
                "\u{2713}",
                "Ready",
                Style::default().fg(theme.running).bold(),
            ),
            TransportStatus::NotInstalled => {
                ("\u{26A0}", not_installed, Style::default().fg(theme.dimmed))
            }
            TransportStatus::TimedOut => (
                "\u{26A0}",
                "Timed out, checking again",
                Style::default().fg(theme.waiting).bold(),
            ),
            TransportStatus::FunnelNotEnabled => (
                "\u{26A0}",
                "Funnel not enabled for this node",
                Style::default().fg(theme.error).bold(),
            ),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{icon} "), status_style),
            Span::styled(status_text, status_style),
        ]));
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), card_inner);
    }

    render_notice(frame, flash_area, theme, flash);
    centered_line(
        frame,
        keys,
        "[←/→] choose  [T] Tailscale  [C] Cloudflare  [Enter] start  [Esc] cancel",
        Style::default().fg(theme.dimmed),
    );
    record_hints(frame, mouse, keys);
}

fn render_pending(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    mouse: &mut ServeMouse,
    title: &str,
    line: &str,
) {
    let inner = render_page(frame, area, title, theme.border, theme.title);
    let banner = vec![
        Line::styled(line, Style::default().fg(theme.text)),
        Line::from(""),
        Line::styled("[Esc] cancel", Style::default().fg(theme.dimmed)),
    ];
    let banner_area = centered_rect(inner, inner.width, 3);
    frame.render_widget(
        Paragraph::new(banner).alignment(Alignment::Center),
        banner_area,
    );
    let keys_row = Rect {
        y: banner_area.bottom().saturating_sub(1),
        height: 1,
        ..banner_area
    };
    record_hints(frame, mouse, keys_row);
}

fn render_starting(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    mouse: &mut ServeMouse,
    mode: ServeMode,
    elapsed: Duration,
    stopping: bool,
) {
    let (title, wait_line1, wait_line2) = if stopping {
        (
            " Stopping daemon... ",
            "Waiting for the owned launch to settle, then stop",
            "No reconnect or mutation will be replayed.",
        )
    } else {
        match mode {
            ServeMode::Tunnel => (
                " Starting HTTPS tunnel... ",
                "Waiting for the daemon to bring the tunnel up",
                "(first-time Tailscale cert provisioning can take 30\u{2013}60s).",
            ),
            ServeMode::Local => (
                " Starting local server... ",
                "Binding on 0.0.0.0 and discovering interfaces",
                "(usually under a second).",
            ),
        }
    };
    let inner = render_page(frame, area, title, theme.border, theme.title);
    let text = Style::default().fg(theme.text);
    let banner = vec![
        Line::from(""),
        Line::styled(wait_line1, text),
        Line::styled(wait_line2, text),
        Line::from(""),
        Line::styled(
            if stopping {
                "[Esc close]".to_owned()
            } else {
                format!("Elapsed: {}s    [Esc close]  [S stop]", elapsed.as_secs())
            },
            Style::default().fg(theme.dimmed),
        ),
    ];
    let banner_area = centered_rect(inner, inner.width, 5);
    frame.render_widget(
        Paragraph::new(banner).alignment(Alignment::Center),
        banner_area,
    );
    let keys_row = Rect {
        y: banner_area.bottom().saturating_sub(1),
        height: 1,
        ..banner_area
    };
    record_hints(frame, mouse, keys_row);
}

/// The scannable block for `url`. Empty without the dashboard bundle: a scan would reach no page.
#[cfg(feature = "web")]
fn render_qr(url: &str) -> String {
    use qrcode::render::unicode::Dense1x2;
    use qrcode::QrCode;

    match QrCode::new(url.as_bytes()) {
        Ok(code) => code
            .render::<Dense1x2>()
            .quiet_zone(true)
            .dark_color(Dense1x2::Dark)
            .light_color(Dense1x2::Light)
            .build(),
        Err(_) => String::from("(QR unavailable; use the URL below)"),
    }
}

#[cfg(not(feature = "web"))]
fn render_qr(_url: &str) -> String {
    String::new()
}

// Each goes on from "open", see `handoff_line`.
const HANDOFF_INSTALL: &str = "the link on any phone or computer. For notifications, install it (iPhone: Share › Add to Home Screen; Android and desktop: the browser's Install app), open it, sign in with the passphrase, and turn them on.";
const HANDOFF_QUICK_TUNNEL: &str = "the link on any phone or computer. The address changes on restart, so an installed app stops working; use Tailscale Funnel for that.";
const HANDOFF_CODE: &str = "the address on any device and type the code, then choose Allow here. For notifications, install it first (iPhone: Share › Add to Home Screen; Android and desktop: the browser's Install app), open it, and type a new code there.";
const HANDOFF_CODE_QUICK_TUNNEL: &str = "the address on any device and type the code, then choose Allow here. The address changes on restart: add the device again then, or use Tailscale Funnel.";

/// What to do on the new device. Tunnel only, because install and push need HTTPS. The host
/// rather than the transport spots a quick tunnel, since a reattached Daemon has no transport.
fn handoff_line(mode: ServeMode, url: &str, one_time: bool, qr_drawn: bool) -> Option<String> {
    if mode != ServeMode::Tunnel || !cfg!(feature = "web") {
        return None;
    }
    let how = if qr_drawn {
        "Scan with your phone's camera, or open"
    } else {
        "Open"
    };
    let quick = super::link_host(url).is_some_and(|host| host.ends_with(".trycloudflare.com"));
    let what = match (one_time, quick) {
        (true, true) => HANDOFF_CODE_QUICK_TUNNEL,
        (true, false) => HANDOFF_CODE,
        (false, true) => HANDOFF_QUICK_TUNNEL,
        (false, false) => HANDOFF_INSTALL,
    };
    Some(format!("{how} {what}"))
}

/// The keys, on as many lines as `width` needs, with no key apart from what it does.
fn key_lines(
    keys: Vec<(&'static str, &'static str)>,
    width: u16,
    key_style: Style,
    text_style: Style,
) -> Vec<Line<'static>> {
    let mut lines = vec![Line::default()];
    for (key, what) in keys {
        let hint = Line::from(vec![
            Span::styled(key, key_style),
            Span::styled(format!(": {what}"), text_style),
        ]);
        let line = lines.last_mut().expect("starts with one line");
        if line.spans.is_empty() {
            *line = hint;
        } else if line.width() + 2 + hint.width() <= width as usize {
            line.push_span("  ");
            line.extend(hint);
        } else {
            lines.push(hint);
        }
    }
    lines
}

/// What the view says in place of the QR code once a new device has used the code.
fn device_lines(step: &DeviceStep, theme: &Theme) -> Option<Vec<Line<'static>>> {
    let text = Style::default().fg(theme.text);
    let strong = Style::default().fg(theme.accent).bold();
    Some(match step {
        DeviceStep::Unavailable | DeviceStep::Code { .. } => return None,
        DeviceStep::Starting => vec![Line::styled("Getting a code...", text)],
        DeviceStep::Asking {
            number, device, ip, ..
        } => vec![
            Line::styled("Allow this device?", strong),
            Line::from(""),
            Line::styled(format!("{device} used your code, from {ip}."), text),
            Line::from(""),
            Line::styled(number.to_string(), strong),
            Line::from(""),
            Line::styled(
                "Allow it only if your new device shows the same number. It can then type into your sessions.",
                text,
            ),
        ],
        DeviceStep::Answered { allow, device } => {
            let doing = if *allow { "Allowing" } else { "Refusing" };
            vec![Line::styled(format!("{doing} {device}..."), text)]
        }
        DeviceStep::Ended(why) => vec![Line::styled(*why, text)],
        DeviceStep::SigningIn { device } => {
            vec![Line::styled(format!("Signing in {device}..."), text)]
        }
        DeviceStep::SignedIn { device } => vec![Line::styled(
            format!("{device} is signed in. Sign it out in the dashboard: Settings, Devices & passkeys."),
            text,
        )],
    })
}

fn render_active(
    view: &ServeView,
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    mouse: &mut ServeMouse,
) {
    let ServeViewState::Active {
        mode,
        urls,
        url_index,
        passphrase,
        funnel,
        opened_at,
        ..
    } = &view.state
    else {
        return;
    };
    let Some(active_url) = urls.get(*url_index).or_else(|| urls.first()) else {
        render_error(
            frame,
            area,
            theme,
            mouse,
            "Daemon started but no URL available yet.",
            None,
            &error_keys(ServeMode::Local, None, false),
        );
        return;
    };
    let elapsed = opened_at.elapsed();
    let is_tunnel = *mode == ServeMode::Tunnel;
    let dimmed = Style::default().fg(theme.dimmed);
    let accent = Style::default().fg(theme.accent);

    let mut keys = Vec::new();
    if matches!(view.device, DeviceStep::Asking { .. }) {
        keys.extend([("A", "allow"), ("N", "not mine")]);
    }
    if urls.len() > 1 {
        keys.push(("Tab", "URL"));
    }
    if is_tunnel {
        keys.push(("G", "new pass"));
    }
    keys.extend([
        ("R", "restart"),
        ("S", "stop"),
        ("?", "help"),
        ("Esc", "close"),
    ]);
    let keys = key_lines(keys, area.width, accent, dimmed);

    frame.render_widget(Clear, area);
    let [header, content, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(10),
        // A pending confirm can wrap to three rows on a narrow terminal, five with the Funnel
        // sentence.
        Constraint::Length(match view.pending_confirm {
            None => 1 + (keys.len() as u16).max(2),
            Some(_)
                if RestartEffect::of(
                    *mode,
                    urls,
                    *funnel,
                    &view.restart_probe,
                    view.running_persists,
                )
                .retakes_funnel =>
            {
                6
            }
            Some(_) => 4,
        }),
    ])
    .areas(area);

    let header_block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(theme.border));
    let header_inner = header_block.inner(header);
    frame.render_widget(header_block, header);
    let long_running = elapsed >= Duration::from_secs(8 * 3600);
    let title_color = if long_running {
        theme.waiting
    } else {
        theme.title
    };
    let mode_label = if is_tunnel { "tunnel" } else { "local" };
    let title = format!(" {} ({mode_label})", view_title());
    let mut header_spans = vec![
        Span::styled(title, Style::default().fg(title_color).bold()),
        Span::styled(format!("  open {}", format_elapsed(elapsed)), dimmed),
    ];
    if long_running {
        header_spans.push(Span::styled(
            "  still need it?",
            Style::default().fg(theme.waiting),
        ));
    }
    if let Some((label, _)) = view.copied.filter(|(_, at)| at.elapsed() < FLASH_TTL) {
        header_spans.push(Span::styled(
            format!("  copied {label}"),
            Style::default().fg(theme.running),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(header_spans)), header_inner);

    let url = active_url.url.as_str();
    let notice = crate::cli::serve::funnel_notice(
        *funnel,
        view.tailnet,
        crate::cli::serve::NoticeSurface::Tui,
    );
    let center = |line: Line<'static>| Paragraph::new(line).alignment(Alignment::Center);
    let labeled = |label: &'static str, value: String, style: Style| {
        center(Line::from(vec![
            Span::styled(label, dimmed),
            Span::styled(value, style),
        ]))
    };

    let row_width = content.width.saturating_sub(2);
    let wrapped = |line: Line<'static>| {
        (
            crate::tui::components::text::wrapped_line_count(&line, row_width) as u16,
            center(line).wrap(Wrap { trim: true }),
        )
    };

    // Each row may carry `(label, drawn value width, value a click copies)`.
    type Copy = Option<(&'static str, u16, String)>;
    // A withdrawn Funnel leaves only a loopback URL, which no phone can scan. A tailnet-only URL
    // still scans from a phone on the tailnet.
    let withdrawn = notice.is_some() && *funnel != crate::server::tunnel::FunnelReach::Tailnet;
    let mut rows: Vec<(u16, Paragraph, Copy)> = Vec::new();
    if let Some(text) = notice {
        let width = content.width.saturating_sub(2).max(1) as usize;
        rows.push((
            text.chars().count().div_ceil(width) as u16 + 1,
            Paragraph::new(text)
                .style(Style::default().fg(theme.waiting))
                .wrap(Wrap { trim: true })
                .alignment(Alignment::Center),
            None,
        ));
    }
    let device_lines = device_lines(&view.device, theme);
    let one_time = match &view.device {
        // Another address picked with Tab keeps its own QR code.
        DeviceStep::Code {
            code,
            link,
            address,
        } if !withdrawn && super::link_host(address) == super::link_host(url) => {
            Some((code, link.as_str()))
        }
        _ => None,
    };
    // On another device a loopback address is that device itself.
    let loopback = super::link_host(url).is_some_and(|host| {
        let host = host.trim_matches(['[', ']']);
        crate::server::classify_host(host) == crate::server::IpKind::Loopback
    });
    let link_shown = !withdrawn && device_lines.is_none();
    let scannable = link_shown && !loopback;
    let (base_url, token) = split_url_and_token(url);
    // Beside a one-time code, the address to open must not carry the token.
    let hide_token = !withdrawn && (one_time.is_some() || device_lines.is_some());
    if let Some(lines) = device_lines {
        let height: usize = lines
            .iter()
            .map(|line| crate::tui::components::text::wrapped_line_count(line, row_width))
            .sum();
        rows.push((
            height as u16,
            Paragraph::new(lines)
                .wrap(Wrap { trim: true })
                .alignment(Alignment::Center),
            None,
        ));
    }
    if let Some((code, link)) = one_time {
        rows.push((
            1,
            labeled("Code: ", code.clone(), accent.bold()),
            Some(("Code: ", code.chars().count() as u16, code.clone())),
        ));
        const COPY: &str = "press C to copy";
        rows.push((
            1,
            labeled("Link: ", COPY.to_owned(), accent),
            Some(("Link: ", COPY.len() as u16, link.to_owned())),
        ));
    }
    let qr_at = rows.len();
    let mut qr_rows: Vec<(u16, Paragraph, Copy)> = Vec::new();
    let mut qr_width = 0;
    if scannable {
        let qr_lines: Vec<Line> = render_qr(one_time.map_or(url, |(_, link)| link))
            .lines()
            .map(|l| Line::styled(l.to_owned(), Style::default().fg(theme.text)))
            .collect();
        qr_width = qr_lines.iter().map(Line::width).max().unwrap_or(0);
        qr_rows.push((
            qr_lines.len() as u16,
            Paragraph::new(qr_lines).alignment(Alignment::Center),
            None,
        ));
        if is_tunnel && one_time.is_none() && token.is_some() && cfg!(feature = "web") {
            let (height, note) = wrapped(Line::styled(
                "This QR code holds your access token. It is not a one-time code.",
                dimmed,
            ));
            qr_rows.push((height, note, None));
        }
    }
    if link_shown && loopback {
        let (height, note) = wrapped(Line::styled(
            "This address works on this computer only.",
            dimmed,
        ));
        rows.push((height, note, None));
    }
    if one_time.is_some() {
        let (height, note) = wrapped(Line::styled(
            "Works once, for two minutes. Don't send it to anyone. A new one follows.",
            dimmed,
        ));
        rows.push((height, note, None));
    }
    if !cfg!(feature = "web") {
        rows.push((
            API_ONLY_ROWS,
            Paragraph::new(API_ONLY_NOTICE)
                .style(dimmed)
                .wrap(Wrap { trim: true })
                .alignment(Alignment::Center),
            None,
        ));
    }
    rows.push((1, Paragraph::new(""), None));
    if let Some(label) = active_url
        .label
        .as_deref()
        .or(withdrawn.then_some("this machine only"))
    {
        rows.push((
            1,
            center(Line::styled(format!("via {}", label), dimmed.italic())),
            None,
        ));
    }
    let (url, token) = if hide_token {
        (base_url.as_str(), None)
    } else {
        (url, token)
    };
    let url_fits =
        "URL: ".len() + url.chars().count() <= content.width.saturating_sub(2).max(1) as usize;
    let width = |s: &str| s.chars().count() as u16;
    // The full URL is copied even when it wraps onto a token row.
    let shown_url = if url_fits { url } else { base_url.as_str() };
    let (height, url_row) = wrapped(Line::from(vec![
        Span::styled("URL: ", dimmed),
        Span::styled(shown_url.to_string(), accent),
    ]));
    rows.push((
        height,
        url_row,
        Some(("URL: ", width(shown_url), url.to_string())),
    ));
    if let Some(token) = token.filter(|_| !url_fits) {
        rows.push((
            1,
            labeled("Token: ", token.to_string(), accent),
            Some(("Token: ", width(token), token.to_string())),
        ));
    }
    if is_tunnel {
        let (value, style, copy) = match passphrase {
            Some(pp) => (
                pp.clone(),
                accent.bold(),
                Some(("Passphrase: ", width(pp), pp.clone())),
            ),
            None => (
                "(set when the daemon started; check the shell that ran `aoe serve`)".to_string(),
                dimmed,
                None,
            ),
        };
        rows.push((1, labeled("Passphrase: ", value, style), copy));
    }

    let mut total: u16 = rows.iter().map(|(h, _, _)| h).sum();
    // No phone reads half a QR code, so in a small terminal the sentence gets its room.
    let qr_height: u16 = qr_rows.iter().map(|(h, _, _)| h).sum();
    let qr_drawn = qr_width <= row_width as usize && total + qr_height <= content.height;
    if qr_drawn {
        total += qr_height;
        rows.splice(qr_at..qr_at, qr_rows);
    } else if qr_height > 0 {
        let (height, note) = wrapped(Line::styled(
            "Make the window larger to see a QR code.",
            dimmed,
        ));
        total += height;
        rows.insert(qr_at, (height, note, None));
    }
    let handoff = handoff_line(*mode, url, one_time.is_some(), qr_drawn);
    if let Some(text) = handoff.filter(|_| scannable) {
        let (height, line) = wrapped(Line::styled(text, dimmed));
        if total + height < content.height {
            total += height + 1;
            rows.insert(0, (height + 1, line, None));
        }
    }
    let top_pad = Constraint::Length(content.height.saturating_sub(total) / 2);
    let constraints = std::iter::once(top_pad)
        .chain(rows.iter().map(|(h, _, _)| Constraint::Length(*h)))
        .chain(std::iter::once(Constraint::Min(0)));
    let chunks = Layout::vertical(constraints)
        .horizontal_margin(1)
        .split(content);
    for ((_, row, copy), chunk) in rows.into_iter().zip(chunks.iter().skip(1)) {
        frame.render_widget(row, *chunk);
        if let Some((label, value_w, value)) = copy {
            let label_w = label.len() as u16;
            let x = crate::tui::dialogs::centered_x(*chunk, label_w + value_w) + label_w;
            let width = value_w.min(chunk.right().saturating_sub(x));
            let what = label.trim_end_matches([':', ' ']);
            mouse
                .copies
                .push(((what, value), Rect::new(x, chunk.y, width, chunk.height)));
        }
    }

    let footer_block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(theme.border));
    let footer_inner = footer_block.inner(footer);
    frame.render_widget(footer_block, footer);
    let asking = view
        .pending_confirm
        .map(|(action, _)| (action, None))
        .or(view.unasked.map(|(action, why)| (action, Some(why))));
    let footer_text = match asking {
        Some((action, unasked)) => {
            let effect = RestartEffect::of(
                *mode,
                urls,
                *funnel,
                &view.restart_probe,
                view.running_persists,
            );
            let (first, effect_text) = match action {
                PendingConfirm::NewPassphrase => (
                    "Press Enter for a new passphrase.",
                    "Every Device signs out.",
                ),
                PendingConfirm::Restart if effect.link == LinkChange::Replaced => {
                    ("Press Enter to restart.", "Agents keep running.")
                }
                PendingConfirm::Restart => (
                    "Press Enter to restart.",
                    match effect.logins {
                        Logins::Kept => "Devices stay signed in; agents keep running.",
                        Logins::Lost => "Every Device signs out; agents keep running.",
                        Logins::Unknown => {
                            "Devices may have to sign in again; agents keep running."
                        }
                    },
                ),
            };
            let link = match effect.link {
                LinkChange::Same => None,
                LinkChange::Replaced if effect.passphrase => {
                    Some("The link changes: re-scan and sign in again.")
                }
                LinkChange::Replaced | LinkChange::Moved => Some("The link changes: re-scan it."),
            };
            let funnel_back = (action == PendingConfirm::Restart && effect.retakes_funnel).then_some(
                "The Funnel link comes back only if no other server holds it; otherwise the Daemon stops and says why.",
            );
            let again = match action {
                PendingConfirm::NewPassphrase => "Press G to check again.",
                PendingConfirm::Restart => "Press R to check again.",
            };
            let (lead, first, cancels) = match unasked {
                None => (None, first, Some("Any other key cancels.")),
                Some(Unasked::EarlyEnter) => {
                    (Some("Enter was pressed before this asked. "), again, None)
                }
                // Only a restart re-checks its effects; a new passphrase always signs everyone out.
                Some(Unasked::Changed) => (
                    Some("What a restart would change is different now. "),
                    again,
                    None,
                ),
            };
            let rest = [effect_text]
                .into_iter()
                .chain(link)
                .chain(funnel_back)
                .chain(cancels);
            let mut spans: Vec<_> = lead
                .map(|lead| Span::styled(lead, dimmed))
                .into_iter()
                .collect();
            spans.push(Span::styled(
                first,
                Style::default().fg(theme.waiting).bold(),
            ));
            spans.extend(rest.map(|s| Span::styled(format!(" {s}"), dimmed)));
            Text::from(Line::from(spans))
        }
        None => Text::from(keys),
    };
    // A confirm may wrap onto the footer's second line.
    frame.render_widget(
        Paragraph::new(footer_text)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        footer_inner,
    );
    record_hints(frame, mouse, footer_inner);
}

/// The help row for R, matching the confirm's sentences.
fn restart_help(effect: RestartEffect) -> String {
    let logins = match effect.logins {
        Logins::Kept => "Devices stay signed in",
        Logins::Lost => "every Device signs out",
        Logins::Unknown => "Devices may have to sign in again",
    };
    let what = match effect.link {
        LinkChange::Replaced if effect.passphrase => "new link, sign in again".to_string(),
        LinkChange::Replaced => "new link".to_string(),
        LinkChange::Moved => format!("new link; {logins}"),
        LinkChange::Same if effect.retakes_funnel => {
            format!("takes the Funnel link back if no other server holds it; {logins}")
        }
        LinkChange::Same if effect.may_change => format!("link may change; {logins}"),
        LinkChange::Same => logins.to_string(),
    };
    format!("Restart the Daemon ({what}; agents keep running)")
}

fn render_help_overlay(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    mode: ServeMode,
    effect: RestartEffect,
) {
    let is_tunnel = mode == ServeMode::Tunnel;
    let width = 72.min(area.width.saturating_sub(4));
    let inner_width = width.saturating_sub(2);
    let heading = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let text = Style::default().fg(theme.text);
    let restart = restart_help(effect);
    let mut shortcuts = Vec::new();
    if is_tunnel {
        shortcuts.push(("A / N", "Allow or refuse a new device, when one asks"));
        shortcuts.push(("C", "Copy the link, while a code for a new device shows"));
        shortcuts.push(("G", "New passphrase (signs every Device out)"));
    }
    shortcuts.extend([
        ("R", restart.as_str()),
        ("S", "Stop the Daemon, return to mode picker"),
        ("Tab", "Cycle URLs (when multiple available)"),
        ("Esc / q", "Close this view (the Daemon keeps running)"),
        ("?", "Toggle this help"),
    ]);

    let mut lines = vec![
        Line::from(""),
        Line::styled("Keyboard Shortcuts", heading),
        Line::from(""),
    ];
    // A long description continues under itself, not under the key column.
    const KEY_COL: u16 = 16;
    for (key, desc) in shortcuts {
        let mut rows = Vec::new();
        crate::tui::markdown::wrap_line_into(
            Line::styled(desc.to_string(), text),
            inner_width.saturating_sub(KEY_COL),
            &mut rows,
        );
        for (i, row) in rows.into_iter().enumerate() {
            let lead = if i == 0 {
                format!("  {key:14}")
            } else {
                " ".repeat(KEY_COL as usize)
            };
            let mut spans = vec![Span::styled(lead, Style::default().fg(theme.waiting))];
            spans.extend(row.spans);
            lines.push(Line::from(spans));
        }
    }
    lines.push(Line::from(""));
    if is_tunnel {
        lines.extend([
            Line::styled("About the passphrase", heading),
            Line::styled("  Second factor for internet-exposed tunnels.", text),
            Line::styled("  Persists across stop/start. Press G to rotate.", text),
        ]);
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "  Press any key to close",
        Style::default().fg(theme.dimmed),
    ));

    let wrap = Wrap { trim: false };
    let height: usize = lines
        .iter()
        .map(|line| crate::tui::components::text::wrapped_line_count_with(line, inner_width, wrap))
        .sum();
    let dialog_area = centered_rect(area, width, height as u16 + 2);
    frame.render_widget(Clear, dialog_area);
    let block = Block::default()
        .style(Style::default().bg(theme.background))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.border))
        .title(format!(" {} help ", view_title()))
        .title_style(heading);
    let inner = block.inner(dialog_area);
    frame.render_widget(block, dialog_area);
    frame.render_widget(Paragraph::new(lines).wrap(wrap), inner);
}

/// Split `https://host/?token=XYZ` into base URL and token for narrow screens.
fn split_url_and_token(url: &str) -> (String, Option<&str>) {
    if let Some(q_start) = url.find("?token=") {
        let token = url[q_start + "?token=".len()..]
            .split('&')
            .next()
            .unwrap_or("");
        if !token.is_empty() {
            return (
                url[..q_start].trim_end_matches('?').to_string(),
                Some(token),
            );
        }
    }
    (url.to_string(), None)
}

/// The keys `error_key` handles for this failure, shown before the way out.
struct ErrorKeys {
    recovery: Vec<&'static str>,
    rest: &'static [&'static str],
}

fn error_keys(mode: ServeMode, transport: Option<TunnelTransport>, reset_armed: bool) -> ErrorKeys {
    // Armed, Enter resets, so no hint offers it as the way out, nor as a click target.
    if reset_armed {
        return ErrorKeys {
            recovery: Vec::new(),
            rest: &["Press Enter to turn off Funnel on its port. Any other key cancels."],
        };
    }
    let mut recovery = Vec::new();
    if mode == ServeMode::Tunnel {
        recovery.push("[P] Pick provider");
    }
    if funnel_reset_applies(mode, transport) {
        recovery.push("[R] Turn off Funnel on its port");
    }
    ErrorKeys {
        recovery,
        rest: &["[S] Force stop", "[Enter] Back to sessions"],
    }
}

fn render_error(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    mouse: &mut ServeMouse,
    message: &str,
    control_error: Option<&str>,
    keys: &ErrorKeys,
) {
    let inner = render_page(frame, area, " Serve failed ", theme.error, theme.error);
    let (recovery, rest) = (keys.recovery.as_slice(), keys.rest);
    const GAP: &str = "    ";
    let one_line = recovery
        .iter()
        .chain(rest)
        .copied()
        .collect::<Vec<_>>()
        .join(GAP);
    // Too wide for one row, recovery keys and the way out take a row each.
    let rows: Vec<String> = if one_line.chars().count() <= inner.width.saturating_sub(2) as usize
        || recovery.is_empty()
    {
        vec![one_line]
    } else {
        vec![recovery.join(GAP), rest.join(GAP)]
    };
    let [body, keys] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(rows.len() as u16)])
            .margin(1)
            .areas(inner);
    let mut content = Text::from(message);
    if let Some(error) = control_error {
        content.lines.push(Line::default());
        content.lines.push(Line::styled(
            "Recovery controls unavailable",
            Style::default().fg(theme.error),
        ));
        content.lines.extend(error.lines().map(Line::raw));
    }
    frame.render_widget(
        Paragraph::new(content)
            .wrap(Wrap { trim: true })
            .style(Style::default().fg(theme.text)),
        body,
    );
    let hint = Style::default().fg(theme.dimmed);
    for (i, row) in rows.iter().enumerate() {
        let line = Rect::new(keys.x, keys.y + i as u16, keys.width, 1);
        centered_line(frame, line, row, hint);
    }
    record_hints(frame, mouse, keys);
}

fn format_elapsed(d: Duration) -> String {
    let total = d.as_secs();
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{}h {:02}m", h, m)
    } else if m > 0 {
        format!("{}m {:02}s", m, s)
    } else {
        format!("{}s", s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::serve::ServeUrl;
    use std::time::Instant;

    fn view(state: ServeViewState) -> ServeView {
        let mut view = ServeView::for_test(state);
        view.running_persists = Some(true);
        view
    }

    fn draw(view: &ServeView) -> ratatui::buffer::Buffer {
        draw_at(view, 100)
    }

    fn draw_at(view: &ServeView, width: u16) -> ratatui::buffer::Buffer {
        crate::tui::dialogs::test_render::draw(width, 40, |f, _| {
            render(view, f, f.area(), &Theme::default())
        })
    }

    /// The text drawn in `rect`, rows joined and box borders blanked, so a wrapped sentence matches.
    fn text_in(buf: &ratatui::buffer::Buffer, rect: Rect) -> String {
        let rows: Vec<String> = (rect.y..rect.bottom())
            .map(|y| {
                (rect.x..rect.right())
                    .map(|x| buf[(x, y)].symbol())
                    .map(|sym| {
                        if "│─╭╮╰╯".contains(sym) {
                            " "
                        } else {
                            sym
                        }
                    })
                    .collect()
            })
            .collect();
        rows.join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn draws_qr(buf: &ratatui::buffer::Buffer) -> bool {
        buf.content()
            .iter()
            .any(|cell| ["\u{2588}", "\u{2580}", "\u{2584}"].contains(&cell.symbol()))
    }

    #[test]
    fn a_withdrawn_funnel_shows_why_instead_of_a_qr_code() {
        use crate::server::tunnel::FunnelReach;
        let loopback = "http://127.0.0.1:8080/?token=t";
        let funnel = "https://host.tailnet.ts.net/?token=t";
        let qr = draws_qr;
        // (Funnel state, the URL serve.url leads with)
        for (reach, url) in [
            (FunnelReach::Lost, loopback),
            (FunnelReach::Unknown, loopback),
            (FunnelReach::Ours, funnel),
        ] {
            let view = view(ServeViewState::Active {
                mode: ServeMode::Tunnel,
                transport: Some(TunnelTransport::Tailscale),
                urls: vec![ServeUrl {
                    label: None,
                    url: url.to_string(),
                }],
                url_index: 0,
                passphrase: Some("correct-horse".to_string()),
                funnel: reach,
                opened_at: Instant::now(),
                log_offset: 0,
            });
            for width in [60, 100] {
                let buf = draw_at(&view, width);
                let screen = text_in(&buf, buf.area);
                let notice = crate::cli::serve::funnel_notice(
                    reach,
                    false,
                    crate::cli::serve::NoticeSurface::Tui,
                );
                if let Some(notice) = notice {
                    assert!(screen.contains(notice), "{reach:?} at {width}: {screen}");
                }
                assert_eq!(
                    screen.contains("via this machine only"),
                    notice.is_some(),
                    "{reach:?} at {width}: {screen}"
                );
                assert!(screen.contains(url), "{reach:?} at {width}: {screen}");
                assert_eq!(
                    qr(&buf),
                    notice.is_none() && cfg!(feature = "web"),
                    "{reach:?} at {width}"
                );
            }
        }
    }

    #[cfg(feature = "web")]
    #[test]
    fn a_tunnel_shows_a_one_time_code_then_asks_at_any_size() {
        let mut view = view(ServeViewState::Active {
            mode: ServeMode::Tunnel,
            transport: Some(TunnelTransport::Tailscale),
            urls: ["https://host.tailnet.ts.net/?token=t", "http://192.0.2.7/"]
                .map(|url| ServeUrl {
                    label: None,
                    url: url.to_owned(),
                })
                .into(),
            url_index: 0,
            passphrase: Some("correct-horse".to_string()),
            funnel: crate::server::tunnel::FunnelReach::Ours,
            opened_at: Instant::now(),
            log_offset: 0,
        });
        let small = |view: &ServeView, width| {
            let buf = crate::tui::dialogs::test_render::draw(width, 24, |f, _| {
                render(view, f, f.area(), &Theme::default())
            });
            assert!(!draws_qr(&buf), "half a QR code at {width}");
            text_in(&buf, buf.area)
        };
        view.device = DeviceStep::Code {
            code: "BCDF-GHJK".to_owned(),
            link: "https://host.tailnet.ts.net/login#code=BCDF-GHJK".to_owned(),
            address: "https://host.tailnet.ts.net".to_owned(),
        };
        let buf = draw(&view);
        let screen = text_in(&buf, buf.area);
        assert!(draws_qr(&buf));
        assert!(!screen.contains("token"), "{screen}");
        assert!(screen.contains("URL: https://host.tailnet.ts.net/ "));
        let link = "https://host.tailnet.ts.net/login#code=BCDF-GHJK";
        assert!(view
            .mouse
            .borrow()
            .copies
            .iter()
            .any(|((_, copied), _)| copied == link));
        for width in [80, 40] {
            let screen = small(&view, width);
            for shown in [
                "Open the address on any device and type the code, then choose Allow here.",
                "Code: BCDF-GHJK",
                "Link: press C to copy",
                "Make the window larger to see a QR code.",
                "A new one follows.",
                "URL: https://host.tailnet.ts.net/ ",
                "Esc: close",
            ] {
                assert!(screen.contains(shown), "{shown} at {width}: {screen}");
            }
        }

        view.device = DeviceStep::Asking {
            id: "one".to_owned(),
            number: 47,
            device: "Safari · iOS".to_owned(),
            ip: "203.0.113.7".to_owned(),
        };
        for width in [80, 40] {
            let screen = small(&view, width);
            for shown in [
                "Safari · iOS used your code, from 203.0.113.7.",
                " 47 ",
                "A: allow",
                "Esc: close",
            ] {
                assert!(screen.contains(shown), "{shown} at {width}: {screen}");
            }
        }

        view.device = DeviceStep::Unavailable;
        let buf = draw_at(&view, 40);
        assert!(draws_qr(&buf));
        assert!(text_in(&buf, buf.area)
            .contains("This QR code holds your access token. It is not a one-time code."));
    }

    #[cfg(feature = "web")]
    #[test]
    fn a_local_view_draws_a_whole_qr_code_but_none_for_this_computer() {
        for (host, height, whole, small) in [
            ("192.0.2.7", 40, true, false),
            ("192.0.2.7", 24, false, true),
            ("localhost", 40, false, false),
            ("[::1]", 40, false, false),
        ] {
            let url = format!("http://{host}:8080/?token={}", "a".repeat(64));
            let view = view(ServeViewState::Active {
                mode: ServeMode::Local,
                transport: None,
                urls: vec![ServeUrl { label: None, url }],
                url_index: 0,
                passphrase: None,
                funnel: crate::server::tunnel::FunnelReach::Ours,
                opened_at: Instant::now(),
                log_offset: 0,
            });
            let buf = crate::tui::dialogs::test_render::draw(80, height, |f, _| {
                render(&view, f, f.area(), &Theme::default())
            });
            let screen = text_in(&buf, buf.area);
            assert_eq!(draws_qr(&buf), whole, "{screen}");
            assert_eq!(screen.contains("Make the window larger"), small, "{screen}");
            let here = screen.contains("This address works on this computer only.");
            assert_eq!(here, !whole && !small, "{screen}");
            assert!(
                screen.contains(&format!("URL: http://{host}:8080/ ")),
                "{screen}"
            );
        }
    }

    #[test]
    fn a_tailnet_route_shows_no_notice_while_private_and_withdraws_when_public() {
        use crate::server::tunnel::FunnelReach;
        let url = "https://host.tailnet.ts.net/?token=t";
        let loopback = "http://127.0.0.1:8080/?token=t";
        // (state, URL on screen, a notice shows)
        for (reach, shown, notice) in [
            (FunnelReach::Tailnet, url, false),
            (FunnelReach::Public, loopback, true),
        ] {
            let mut view = view(ServeViewState::Active {
                mode: ServeMode::Tunnel,
                transport: None,
                urls: vec![ServeUrl {
                    label: None,
                    url: shown.to_string(),
                }],
                url_index: 0,
                passphrase: Some("correct-horse".to_string()),
                funnel: reach,
                opened_at: Instant::now(),
                log_offset: 0,
            });
            view.tailnet = true;
            let text = crate::cli::serve::funnel_notice(
                reach,
                true,
                crate::cli::serve::NoticeSurface::Tui,
            );
            assert_eq!(text.is_some(), notice, "{reach:?}");
            let buf = draw_at(&view, 100);
            let screen = text_in(&buf, buf.area);
            if let Some(text) = text {
                assert!(screen.contains(text), "{reach:?}: {screen}");
            }
            assert!(screen.contains(shown), "{reach:?}: {screen}");
            assert!(!screen.contains("Funnel is off"), "{reach:?}: {screen}");
            assert_eq!(
                draws_qr(&buf),
                !notice && cfg!(feature = "web"),
                "{reach:?}"
            );
        }
    }

    /// Reattach and a launch open Active through `running`. A read between the daemon's two
    /// writes (no marker yet, the loopback-only URL) shows the Unknown notice, never a QR
    /// code for the loopback address.
    #[test]
    fn a_half_published_read_opens_active_with_the_unknown_notice() {
        use crate::server::tunnel::FunnelReach;
        let loopback = "http://127.0.0.1:8080/?token=t";
        let view = view(super::super::ServeViewState::running(
            ServeMode::Tunnel,
            Some(TunnelTransport::Tailscale),
            Some("correct-horse".to_string()),
            vec![ServeUrl {
                label: None,
                url: loopback.to_string(),
            }],
            FunnelReach::Ours,
            0,
        ));
        let notice = crate::cli::serve::funnel_notice(
            FunnelReach::Unknown,
            false,
            crate::cli::serve::NoticeSurface::Tui,
        )
        .unwrap();
        for width in [60, 100] {
            let buf = draw_at(&view, width);
            let screen = text_in(&buf, buf.area);
            assert!(screen.contains(notice), "at {width}: {screen}");
            assert!(screen.contains(loopback), "at {width}: {screen}");
            assert!(!draws_qr(&buf), "at {width}: a QR for the loopback URL");
        }
    }

    #[test]
    fn picker_shows_the_full_unreadable_record_remedy_above_its_controls() {
        let path = std::path::Path::new(
            "/home/使用者/agent-of-empires/another-long-application-directory/serve.supervisor.0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        );
        let note = crate::daemon::serve_files::unreadable_record(path);
        let mut view = view(ServeViewState::ModePicker {
            selected: ServeMode::Local,
            tunnel_available: true,
            local_available: true,
            flash: None,
        });
        view.stop_note = Some(note.clone());
        for width in [74, 60] {
            let buf = crate::tui::dialogs::test_render::draw(width, 24, |f, _| {
                render(&view, f, f.area(), &Theme::default())
            });
            let mouse = view.mouse.borrow();
            let cards_bottom = mouse.keys[..2]
                .iter()
                .map(|(_, rect)| rect.bottom())
                .max()
                .unwrap();
            let footer = mouse.keys[2..]
                .iter()
                .find(|(key, _)| key.code == KeyCode::Enter)
                .map(|(_, rect)| *rect)
                .expect("continue hint remains visible");
            let notice = text_in(
                &buf,
                Rect::new(1, cards_bottom, width - 2, footer.y - cards_bottom),
            );
            // Long path components can wrap mid-word; compare their painted characters,
            // not the whitespace the buffer reader inserts between visual rows.
            let compact = |text: &str| {
                text.chars()
                    .filter(|ch| !ch.is_whitespace())
                    .collect::<String>()
            };
            assert_eq!(compact(&notice), compact(&note), "at {width}: {notice}");
            assert!(notice.contains("Your Sessions are saved."), "{notice}");
            assert!(
                notice.contains("delete the file and try again."),
                "{notice}"
            );
            assert!(text_in(&buf, mouse.keys[0].1).contains("Local network"));
            assert!(text_in(&buf, mouse.keys[1].1).contains("Internet (HTTPS)"));
            drop(mouse);
            assert_eq!(
                view.handle_click(footer.x, footer.y).map(|key| key.code),
                Some(KeyCode::Enter)
            );
        }
    }

    #[test]
    fn card_clicks_select_by_arrow_then_confirm_and_footers_match_their_keys() {
        let picker = ServeViewState::ModePicker {
            selected: ServeMode::Local,
            tunnel_available: true,
            local_available: true,
            flash: None,
        };
        let providers = ServeViewState::Confirm {
            selected: TunnelTransport::Cloudflare,
            tailscale: TransportStatus::Ready,
            cloudflare: TransportStatus::Ready,
            flash: None,
        };
        for (state, card, arrow, footer, hints) in [
            (
                picker,
                "Internet (HTTPS)",
                KeyCode::Right,
                "[←/→] choose  [Enter] continue  [Esc] cancel",
                vec![("[Enter]", KeyCode::Enter), ("[Esc]", KeyCode::Esc)],
            ),
            (
                providers,
                "Tailscale Funnel",
                KeyCode::Left,
                "[←/→] choose  [T] Tailscale  [C] Cloudflare  [Enter] start  [Esc] cancel",
                vec![
                    ("[T]", KeyCode::Char('T')),
                    ("[C]", KeyCode::Char('C')),
                    ("[Enter]", KeyCode::Enter),
                    ("[Esc]", KeyCode::Esc),
                ],
            ),
        ] {
            let mut view = view(state);
            let buf = draw(&view);
            crate::tui::dialogs::test_render::find(&buf, footer);
            for (hint, code) in hints {
                let (x, y) = crate::tui::dialogs::test_render::find(&buf, hint);
                assert_eq!(
                    view.handle_click(x, y).map(|k| k.code),
                    Some(code),
                    "{hint}"
                );
            }
            let (x, y) = crate::tui::dialogs::test_render::find(&buf, card);
            assert_eq!(
                view.handle_click(x, y).map(|k| k.code),
                Some(arrow),
                "{card}"
            );
            view.handle_key(KeyEvent::from(arrow));
            draw(&view);
            assert_eq!(
                view.handle_click(x, y).map(|k| k.code),
                Some(KeyCode::Enter),
                "{card}"
            );
        }
    }
}
