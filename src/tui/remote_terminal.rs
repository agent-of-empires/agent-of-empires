//! Remote tmux view over the same live stream used by the dashboard.
use anyhow::{Context, Result};
use base64::Engine;
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures_util::{SinkExt, StreamExt};
use ratatui::{
    backend::CrosstermBackend,
    layout::Rect,
    style::{Modifier, Style},
    text::Text,
    widgets::Paragraph,
    Terminal,
};
use std::io::Stdout;
use tokio_tungstenite::tungstenite::Message;
use unicode_width::UnicodeWidthChar;

use crate::daemon::{
    live::{LiveClientMessage, LivePaneMeta, LiveServerMessage},
    websocket::NativeSocket,
    DaemonEndpoint,
};

async fn send(socket: &mut NativeSocket, message: Message) -> Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        match socket {
            NativeSocket::Unix(stream) => stream.send(message).await,
            NativeSocket::Tcp(stream) => stream.send(message).await,
        }
    })
    .await
    .context("terminal input send timed out; delivery is unknown and input was not replayed")??;
    Ok(())
}

async fn control(socket: &mut NativeSocket, message: LiveClientMessage) -> Result<()> {
    send(
        socket,
        Message::Text(serde_json::to_string(&message)?.into()),
    )
    .await
}

async fn receive(
    socket: &mut NativeSocket,
) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
    match socket {
        NativeSocket::Unix(stream) => stream.next().await,
        NativeSocket::Tcp(stream) => stream.next().await,
    }
}

fn paste(text: String) -> LiveClientMessage {
    LiveClientMessage::Paste {
        text,
        submit: false,
    }
}

fn mouse_bytes(mouse: MouseEvent, sgr: bool) -> Option<Vec<u8>> {
    let (mut button, release) = match mouse.kind {
        MouseEventKind::Down(button) | MouseEventKind::Up(button) => (
            match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
            },
            matches!(mouse.kind, MouseEventKind::Up(_)),
        ),
        MouseEventKind::Drag(button) => (
            32 + match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
            },
            false,
        ),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        _ => return None,
    };
    button += u8::from(mouse.modifiers.contains(KeyModifiers::SHIFT)) * 4
        + u8::from(mouse.modifiers.contains(KeyModifiers::ALT)) * 8
        + u8::from(mouse.modifiers.contains(KeyModifiers::CONTROL)) * 16;
    if sgr {
        Some(
            format!(
                "\x1b[<{button};{};{}{}",
                usize::from(mouse.column) + 1,
                usize::from(mouse.row) + 1,
                if release { 'm' } else { 'M' }
            )
            .into_bytes(),
        )
    } else if mouse.column < 223 && mouse.row < 223 {
        Some(vec![
            0x1b,
            b'[',
            b'M',
            if release { 35 } else { button + 32 },
            mouse.column as u8 + 33,
            mouse.row as u8 + 33,
        ])
    } else {
        None
    }
}

fn image_path(value: &serde_json::Value) -> Result<String> {
    let path = value["path"]
        .as_str()
        .context("image upload returned no path")?;
    anyhow::ensure!(
        path.starts_with('/') && !path.chars().any(char::is_control),
        "image upload returned an invalid path"
    );
    // Quote the attachment path, not a command. Enter is never sent here.
    Ok(format!(
        "{} ",
        crate::session::environment::shell_escape(path)
    ))
}

async fn upload_image(
    client: &crate::acp::client::HttpClient,
    socket: &mut NativeSocket,
    id: &str,
    bytes: Vec<u8>,
) -> Result<()> {
    let path = upload_image_path(client, id, bytes).await?;
    control(socket, paste(path)).await
}

pub(super) async fn upload_image_path(
    client: &crate::acp::client::HttpClient,
    id: &str,
    bytes: Vec<u8>,
) -> Result<String> {
    anyhow::ensure!(
        bytes.len() <= 5 * 1024 * 1024,
        "image exceeds the 5 MiB upload limit"
    );
    let body = serde_json::json!({"mime_type":"image/png", "data":base64::engine::general_purpose::STANDARD.encode(bytes)});
    let value = client
        .mutate(
            reqwest::Method::POST,
            &format!("/api/sessions/{id}/paste-image"),
            Some(body),
        )
        .await?;
    image_path(&value)
}

#[derive(Default)]
struct Screen {
    text: Text<'static>,
    meta: LivePaneMeta,
    scroll: usize,
    owner: bool,
    selection: Option<((u16, u16), (u16, u16))>,
    held: Option<Text<'static>>,
    held_wrapped: Vec<u32>,
    notice: String,
}

fn selected_text(
    text: &Text<'_>,
    start: (u16, u16),
    end: (u16, u16),
    top: usize,
    wrapped: &[u32],
) -> String {
    let (start, end) = if (start.1, start.0) <= (end.1, end.0) {
        (start, end)
    } else {
        (end, start)
    };
    (start.1..=end.1)
        .filter_map(|row| {
            text.lines.get(top + row as usize).map(|line| {
                let mut column = 0;
                let left = if row == start.1 { start.0 as usize } else { 0 };
                let right = if row == end.1 {
                    end.0 as usize + 1
                } else {
                    usize::MAX
                };
                let mut result = String::new();
                for ch in line.spans.iter().flat_map(|span| span.content.chars()) {
                    let width = ch.width().unwrap_or(0);
                    if column >= left && column < right {
                        result.push(ch);
                    }
                    column += width;
                }
                if row < end.1 && !wrapped.contains(&((top + row as usize) as u32)) {
                    format!("{}\n", result.trim_end())
                } else {
                    result
                }
            })
        })
        .collect::<Vec<_>>()
        .concat()
}

impl Screen {
    fn finish_selection(&mut self, rows: u16) -> Option<String> {
        let (start, end) = self.selection?;
        let text = selected_text(
            self.visible(),
            start,
            end,
            self.top(rows),
            &self.held_wrapped,
        );
        self.selection = None;
        self.held = None;
        Some(text)
    }

    fn release_selection(&mut self, point: (u16, u16), rows: u16, cols: u16) -> Option<String> {
        self.selection.as_mut()?.1 = (
            point.0.min(cols.saturating_sub(1)),
            point.1.min(rows.saturating_sub(1)),
        );
        self.finish_selection(rows)
    }

    fn application_mouse(&self, mut mouse: MouseEvent, rows: u16) -> Option<Vec<u8>> {
        let screen_start = self
            .text
            .lines
            .len()
            .saturating_sub(self.meta.rows as usize);
        let y = (self.top(rows) + mouse.row as usize).checked_sub(screen_start)?;
        if y >= self.meta.rows as usize {
            return None;
        }
        mouse.row = y as u16;
        if let Some(pane) = self.meta.pane0 {
            mouse.column = mouse.column.checked_sub(pane.left)?;
            mouse.row = mouse.row.checked_sub(pane.top)?;
            if mouse.column >= pane.cols || mouse.row >= pane.rows {
                return None;
            }
        }
        mouse_bytes(mouse, self.meta.mouse_sgr)
    }

    fn cursor(&self, rows: u16, columns: u16) -> Option<(u16, u16)> {
        if self.scroll != 0 || self.selection.is_some() {
            return None;
        }
        let cursor = self.meta.cursor?;
        let screen_start = self
            .text
            .lines
            .len()
            .saturating_sub(self.meta.rows as usize);
        let y = (screen_start + cursor.y as usize).checked_sub(self.top(rows))?;
        (y < rows as usize && cursor.x < columns).then_some((cursor.x, y as u16))
    }
    fn visible(&self) -> &Text<'static> {
        self.held.as_ref().unwrap_or(&self.text)
    }

    fn top(&self, rows: u16) -> usize {
        self.visible()
            .lines
            .len()
            .saturating_sub(rows as usize)
            .saturating_sub(self.scroll)
    }

    fn draw(&self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
        terminal.draw(|frame| {
            let area = frame.area();
            let rows = area.height.saturating_sub(1);
            let top = self.top(rows);
            frame.render_widget(
                Paragraph::new(self.visible().clone())
                    .scroll((top.min(u16::MAX as usize) as u16, 0)),
                Rect::new(0, 0, area.width, rows),
            );
            if let Some(cursor) = self.cursor(rows, area.width) {
                frame.set_cursor_position(cursor);
            }
            if let Some((start, end)) = self.selection {
                let (start, end) = if (start.1, start.0) <= (end.1, end.0) {
                    (start, end)
                } else {
                    (end, start)
                };
                for y in start.1..=end.1.min(rows.saturating_sub(1)) {
                    let left = if y == start.1 { start.0 } else { 0 };
                    let right = if y == end.1 {
                        end.0.saturating_add(1)
                    } else {
                        area.width
                    };
                    for x in left..right.min(area.width) {
                        frame.buffer_mut()[(x, y)]
                            .set_style(Style::default().add_modifier(Modifier::REVERSED));
                    }
                }
            }
            let state = if self.owner {
                "Ctrl+V=image · Shift+drag=copy"
            } else {
                "View only · Ctrl+O=take control"
            };
            frame.render_widget(
                Paragraph::new(format!("Ctrl+Q=back · {state} · {}", self.notice)),
                Rect::new(0, rows, area.width, 1),
            );
        })?;
        Ok(())
    }
}

pub(super) async fn run(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    events: &mut EventStream,
    endpoint: DaemonEndpoint,
    session: &str,
) -> Result<()> {
    let id = crate::daemon::transport::path_segment(session)?.to_string();
    let mut socket =
        crate::acp::client::ws::connect_session(&endpoint, &format!("/sessions/{id}/live-ws"), "")
            .await?;
    let client = crate::acp::client::HttpClient::new(endpoint)?;
    control(
        &mut socket,
        LiveClientMessage::Caps {
            deflate: false,
            patch: false,
        },
    )
    .await?;
    let size = terminal.size()?;
    control(
        &mut socket,
        LiveClientMessage::Resize {
            cols: size.width.max(1),
            rows: size.height.saturating_sub(1).max(1),
        },
    )
    .await?;
    let mut screen = Screen::default();
    screen.draw(terminal)?;
    loop {
        tokio::select! {
            message = receive(&mut socket) => {
                match message.context("terminal connection closed; input was not replayed")?? {
                    Message::Text(raw) => match serde_json::from_str::<LiveServerMessage>(&raw)? {
                        LiveServerMessage::Frame { content, meta, .. } => {
                            screen.text = super::components::preview::parse_output_text(&content);
                            screen.meta = meta;
                        }
                        LiveServerMessage::SizeOwner { is_owner, .. } => { screen.owner = is_owner; }
                        LiveServerMessage::Clipboard { text } if screen.owner => { super::clipboard::copy_to_clipboard(&text); }
                        LiveServerMessage::Patch { .. } => { control(&mut socket, LiveClientMessage::Resync).await?; }
                        _ => {}
                    },
                    Message::Ping(data) => { send(&mut socket, Message::Pong(data)).await?; }
                    Message::Close(_) => anyhow::bail!("terminal connection closed; input was not replayed"),
                    _ => {}
                }
            }
            event = events.next() => {
                let Some(event) = event else { break; };
                match event? {
                    Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) { break; }
                        if key.code == KeyCode::Char('o') && key.modifiers == KeyModifiers::CONTROL {
                            control(&mut socket, LiveClientMessage::Claim).await?;
                            continue;
                        }
                        if !screen.owner { continue; }
                        if key.code == KeyCode::Char('v') && key.modifiers == KeyModifiers::CONTROL {
                            match tokio::task::spawn_blocking(crate::process::read_clipboard_png).await? {
                                Ok(Some(bytes)) => {
                                    screen.notice = "Uploading clipboard image…".into();
                                    screen.draw(terminal)?;
                                    match upload_image(&client, &mut socket, &id, bytes).await {
                                        Ok(()) => { screen.notice = "Image path sent; press Enter to submit".into(); }
                                        Err(error) => { screen.notice = format!("Image upload unconfirmed: {error}. Not retried"); }
                                    }
                                }
                                Ok(None) => { screen.notice = "No PNG image in the local clipboard; use terminal paste for text".into(); }
                                Err(error) => { screen.notice = error.to_string(); }
                            }
                        } else {
                            #[cfg(unix)]
                            { let bytes = super::home::terminal_key_bytes(key); if !bytes.is_empty() { send(&mut socket, Message::Binary(bytes.into())).await?; } }
                        }
                        screen.scroll = 0;
                        screen.selection = None;
                        screen.held = None;
                    }
                    Event::Paste(text) if screen.owner => { control(&mut socket, paste(text)).await?; }
                    Event::Resize(cols, rows) => { control(&mut socket, LiveClientMessage::Resize { cols: cols.max(1), rows: rows.saturating_sub(1).max(1) }).await?; }
                    Event::Mouse(mouse) => {
                        let size = terminal.size()?;
                        let rows = size.height.saturating_sub(1);
                        if matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left)) && screen.selection.is_some() {
                            if let Some(text) = screen.release_selection((mouse.column, mouse.row), rows, size.width) {
                                if !text.is_empty() { super::clipboard::copy_to_clipboard(&text); screen.notice = "Copied selection".into(); }
                            }
                            screen.draw(terminal)?;
                            continue;
                        }
                        if mouse.row >= rows { continue; }
                        let own_selection = mouse.modifiers.contains(KeyModifiers::SHIFT) || !screen.meta.mouse || !screen.owner || screen.selection.is_some() || screen.scroll != 0;
                        if own_selection {
                            match mouse.kind {
                                MouseEventKind::Down(MouseButton::Left) => {
                                    let point = (mouse.column, mouse.row); screen.selection = Some((point, point)); screen.held = Some(screen.text.clone()); screen.held_wrapped = screen.meta.wrapped.clone();
                                }
                                MouseEventKind::Drag(MouseButton::Left) => { if let Some((_, end)) = &mut screen.selection { *end = (mouse.column, mouse.row); } }
                                MouseEventKind::ScrollUp => { screen.scroll = screen.scroll.saturating_add(3).min(screen.visible().lines.len().saturating_sub(rows as usize)); }
                                MouseEventKind::ScrollDown => { screen.scroll = screen.scroll.saturating_sub(3); }
                                _ => {}
                            }
                        } else if screen.owner {
                            if let Some(bytes) = screen.application_mouse(mouse, rows) {
                                send(&mut socket, Message::Binary(bytes.into())).await?;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        screen.draw(terminal)?;
    }
    let _ = send(&mut socket, Message::Close(None)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_protocol_follows_the_panes_sgr_or_legacy_mode() {
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(mouse_bytes(click, true).unwrap(), b"\x1b[<0;5;3M");
        assert_eq!(mouse_bytes(click, false).unwrap(), b"\x1b[M %#");
        let release = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..click
        };
        assert_eq!(mouse_bytes(release, true).unwrap(), b"\x1b[<0;5;3m");
        assert_eq!(mouse_bytes(release, false).unwrap(), b"\x1b[M#%#");
        assert!(mouse_bytes(
            MouseEvent {
                column: 223,
                ..click
            },
            false
        )
        .is_none());
    }

    #[test]
    fn releasing_a_copy_selection_restores_application_mouse_routing() {
        let mut screen = Screen {
            text: Text::from("hello"),
            held: Some(Text::from("hello")),
            selection: Some(((0, 0), (4, 0))),
            ..Screen::default()
        };
        assert_eq!(screen.finish_selection(1).as_deref(), Some("hello"));
        assert!(screen.selection.is_none());
        assert!(screen.held.is_none());
    }

    #[test]
    fn selection_release_in_the_footer_clamps_and_unfreezes_the_view() {
        let mut screen = Screen {
            text: Text::from("first\nlast"),
            held: Some(Text::from("first\nlast")),
            selection: Some(((0, 0), (1, 0))),
            ..Screen::default()
        };
        assert_eq!(
            screen.release_selection((99, 2), 2, 5).as_deref(),
            Some("first\nlast")
        );
        assert!(screen.selection.is_none());
        assert!(screen.held.is_none());
    }

    #[test]
    fn application_mouse_maps_the_viewport_into_the_target_pane() {
        let screen = Screen {
            text: Text::from("history\nborder\ncontent\ncontent\nborder"),
            meta: LivePaneMeta {
                rows: 4,
                mouse_sgr: true,
                pane0: Some(crate::daemon::live::LivePane0 {
                    left: 2,
                    top: 1,
                    cols: 5,
                    rows: 2,
                }),
                ..LivePaneMeta::default()
            },
            ..Screen::default()
        };
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(screen.application_mouse(click, 5).unwrap(), b"\x1b[<0;2;1M");
        assert_eq!(
            screen
                .application_mouse(MouseEvent { row: 0, ..click }, 3)
                .unwrap(),
            b"\x1b[<0;2;1M"
        );
        for (column, row) in [(1, 2), (7, 2), (3, 1), (3, 4), (3, 0)] {
            assert!(screen
                .application_mouse(
                    MouseEvent {
                        column,
                        row,
                        ..click
                    },
                    5
                )
                .is_none());
        }
    }

    #[test]
    fn cursor_accounts_for_history_and_a_different_owner_viewport() {
        let mut screen = Screen {
            text: Text::from("history1\nhistory2\nhistory3\nhistory4\nscreen1\nscreen2"),
            meta: LivePaneMeta {
                rows: 2,
                cursor: Some(crate::daemon::live::LiveCursor { x: 3, y: 1 }),
                ..LivePaneMeta::default()
            },
            ..Screen::default()
        };
        assert_eq!(screen.cursor(5, 80), Some((3, 4)));
        assert_eq!(screen.cursor(2, 80), Some((3, 1)));
        assert_eq!(screen.cursor(1, 80), Some((3, 0)));
        screen.meta.cursor.as_mut().unwrap().y = 0;
        assert_eq!(screen.cursor(1, 80), None);
    }

    #[tokio::test]
    async fn upload_and_paste_are_scoped_to_one_session_and_do_not_submit() {
        use axum::{
            extract::ws::{Message as ServerMessage, WebSocketUpgrade},
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let uploads = Arc::new(AtomicUsize::new(0));
        let (sent, received) = tokio::sync::oneshot::channel();
        let sender = Arc::new(tokio::sync::Mutex::new(Some(sent)));
        let counted = uploads.clone();
        let app = Router::new()
            .route(
                "/api/sessions/exact/paste-image",
                post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let counted = counted.clone();
                    async move {
                        counted.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(body["mime_type"], "image/png");
                        axum::Json(
                            serde_json::json!({"path":"/project/.aoe-pasted-images/one.png"}),
                        )
                    }
                }),
            )
            .route(
                "/sessions/exact/live-ws",
                get(move |ws: WebSocketUpgrade| {
                    let received = sender.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            if let Some(Ok(ServerMessage::Text(text))) = socket.recv().await {
                                received
                                    .lock()
                                    .await
                                    .take()
                                    .unwrap()
                                    .send(text.to_string())
                                    .unwrap();
                            }
                        })
                        .into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let endpoint = DaemonEndpoint::new(
            format!("http://{address}"),
            None,
            crate::daemon::Source::Env,
        );
        let client = crate::acp::client::HttpClient::new(endpoint.clone()).unwrap();
        let mut socket =
            crate::acp::client::ws::connect_session(&endpoint, "/sessions/exact/live-ws", "")
                .await
                .unwrap();
        upload_image(&client, &mut socket, "exact", b"fixture".to_vec())
            .await
            .unwrap();
        let wire: serde_json::Value = serde_json::from_str(
            &tokio::time::timeout(std::time::Duration::from_secs(3), received)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(wire["type"], "paste");
        assert_eq!(wire["submit"], false);
        assert!(wire["text"]
            .as_str()
            .unwrap()
            .contains("/project/.aoe-pasted-images/one.png"));
        assert_eq!(uploads.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[test]
    fn clipboard_selection_uses_terminal_cells_and_normalizes_reverse_drags() {
        let text = Text::from("prefix\na界bc\nlast");
        assert_eq!(selected_text(&text, (1, 0), (3, 0), 1, &[]), "界b");
        assert_eq!(selected_text(&text, (3, 0), (1, 0), 1, &[]), "界b");
        assert_eq!(selected_text(&text, (1, 0), (2, 1), 1, &[]), "界bc\nlas");
        assert_eq!(selected_text(&text, (1, 0), (2, 1), 1, &[1]), "界bclas");
    }

    #[test]
    fn uploaded_paths_cannot_submit_or_inject_terminal_controls() {
        for path in ["relative", "/tmp/x\ncommand", "/tmp/x\x1b[200~"] {
            assert!(image_path(&serde_json::json!({"path":path})).is_err());
        }
        let path = image_path(
            &serde_json::json!({"path":"/project with spaces/.aoe-pasted-images/image.png"}),
        )
        .unwrap();
        assert!(path.contains("project with spaces"));
        let wire = serde_json::to_value(paste(path)).unwrap();
        assert_eq!(wire["submit"], false);
        assert!(!wire["text"].as_str().unwrap().contains('\r'));
    }
}
