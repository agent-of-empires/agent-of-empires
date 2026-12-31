//! Client attachments to a Session's surfaces, and the terminal surface's one raw-key writer.
//!
//! A surface takes any number of attachments over the connection that opened it. The terminal
//! surface has one `live_send` writer: the first attachment holds it, another takes it over, and
//! the previous holder drops to read-only. Attachments are persisted in the app directory so a
//! Daemon restart does not forget who holds the writer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

/// A Daemon-served view of a Session. `terminal` exists only on a pane runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceKind {
    Terminal,
    Structured,
}

impl SurfaceKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "terminal" => Some(Self::Terminal),
            "structured" => Some(Self::Structured),
            _ => None,
        }
    }
}

/// The Client program that owns an attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceClient {
    Web,
    Tui,
    Cli,
}

/// One Client connection attached to one surface of one Session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceAttachment {
    pub id: String,
    pub client: SurfaceClient,
    /// Opaque id the Client gave for the connection this attachment lives on.
    pub connection: String,
    /// True only for the terminal surface's raw-key writer.
    pub live_send: bool,
}

/// What a surface's attachment record holds now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SurfaceAttachmentsView {
    pub session: String,
    pub surface: SurfaceKind,
    /// The terminal attachment that holds `live_send`; absent on the structured surface.
    pub writer: Option<String>,
    pub attachments: Vec<SurfaceAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedSurface {
    pub attachment: SurfaceAttachment,
    pub view: SurfaceAttachmentsView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetachOutcome {
    Detached(SurfaceAttachmentsView),
    NotFound,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessionRecord {
    #[serde(default)]
    terminal: Vec<SurfaceAttachment>,
    #[serde(default)]
    structured: Vec<SurfaceAttachment>,
    #[serde(default)]
    updated_at_ms: u64,
}

impl SessionRecord {
    fn list(&self, surface: SurfaceKind) -> &Vec<SurfaceAttachment> {
        match surface {
            SurfaceKind::Terminal => &self.terminal,
            SurfaceKind::Structured => &self.structured,
        }
    }

    fn list_mut(&mut self, surface: SurfaceKind) -> &mut Vec<SurfaceAttachment> {
        match surface {
            SurfaceKind::Terminal => &mut self.terminal,
            SurfaceKind::Structured => &mut self.structured,
        }
    }
}

/// Most Sessions the persisted record keeps; one per Session, so this only bounds Sessions
/// that no longer exist.
const MAX_SESSIONS: usize = 256;

#[derive(Clone, Default)]
pub struct SurfaceAttachments {
    sessions: Arc<Mutex<HashMap<String, SessionRecord>>>,
    /// Where the record outlives the process. Absent in unit tests and in-memory states.
    store: Option<Arc<PathBuf>>,
}

impl SurfaceAttachments {
    /// A record also kept at `path`, read back so attachments survive a Daemon restart.
    pub fn with_store(path: PathBuf) -> Self {
        let sessions = load_sessions(&path);
        Self {
            sessions: Arc::new(Mutex::new(sessions)),
            store: Some(Arc::new(path)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, SessionRecord>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Attach a connection, or return its existing attachment. The terminal surface's first
    /// attachment holds `live_send`; `takeover` moves it from the current holder to this one.
    pub fn attach(
        &self,
        session: &str,
        surface: SurfaceKind,
        client: SurfaceClient,
        connection: &str,
        takeover: bool,
    ) -> AttachedSurface {
        let mut sessions = self.lock();
        let record = sessions.entry(session.to_string()).or_default();
        let list = record.list_mut(surface);
        let existing = list
            .iter()
            .position(|entry| entry.client == client && entry.connection == connection);
        let index = match existing {
            Some(index) => {
                if surface == SurfaceKind::Terminal && takeover && !list[index].live_send {
                    for entry in list.iter_mut() {
                        entry.live_send = false;
                    }
                    list[index].live_send = true;
                }
                index
            }
            None => {
                let live_send = if surface == SurfaceKind::Terminal && takeover {
                    for entry in list.iter_mut() {
                        entry.live_send = false;
                    }
                    true
                } else {
                    surface == SurfaceKind::Terminal && list.is_empty()
                };
                list.push(SurfaceAttachment {
                    id: uuid::Uuid::new_v4().to_string(),
                    client,
                    connection: connection.to_string(),
                    live_send,
                });
                list.len() - 1
            }
        };
        let attachment = list[index].clone();
        record.updated_at_ms = now_ms();
        let view = view_of(session, surface, record);
        self.save(&mut sessions);
        AttachedSurface { attachment, view }
    }

    /// Remove one attachment from a surface. If it held `live_send`, the earliest remaining
    /// attachment takes it so a non-empty terminal surface still has one writer.
    pub fn detach(
        &self,
        session: &str,
        surface: SurfaceKind,
        attachment_id: &str,
    ) -> DetachOutcome {
        let mut sessions = self.lock();
        let Some(record) = sessions.get_mut(session) else {
            return DetachOutcome::NotFound;
        };
        let list = record.list_mut(surface);
        let Some(index) = list.iter().position(|entry| entry.id == attachment_id) else {
            return DetachOutcome::NotFound;
        };
        let removed_was_writer = list.remove(index).live_send;
        if surface == SurfaceKind::Terminal && removed_was_writer {
            if let Some(next) = list.first_mut() {
                next.live_send = true;
            }
        }
        record.updated_at_ms = now_ms();
        let view = view_of(session, surface, record);
        if record.terminal.is_empty() && record.structured.is_empty() {
            sessions.remove(session);
        }
        self.save(&mut sessions);
        DetachOutcome::Detached(view)
    }

    /// Drop a Session's attachment record, e.g. when the Session is deleted.
    pub fn remove_session(&self, session: &str) {
        let mut sessions = self.lock();
        sessions.remove(session);
        self.save(&mut sessions);
    }

    pub fn view(&self, session: &str, surface: SurfaceKind) -> SurfaceAttachmentsView {
        let sessions = self.lock();
        sessions
            .get(session)
            .map(|record| view_of(session, surface, record))
            .unwrap_or_else(|| SurfaceAttachmentsView {
                session: session.to_string(),
                surface,
                writer: None,
                attachments: Vec::new(),
            })
    }

    fn save(&self, sessions: &mut HashMap<String, SessionRecord>) {
        let Some(path) = &self.store else {
            return;
        };
        trim_sessions(sessions);
        if let Err(error) = save_sessions(path, sessions) {
            tracing::warn!(
                target: "http.surface",
                path = %path.display(),
                %error,
                "could not persist surface attachments"
            );
        }
    }
}

fn now_ms() -> u64 {
    u64::try_from(crate::time::Timestamp::now().as_millis()).unwrap_or(0)
}

fn view_of(session: &str, surface: SurfaceKind, record: &SessionRecord) -> SurfaceAttachmentsView {
    let attachments = record.list(surface).clone();
    let writer = attachments
        .iter()
        .find(|entry| entry.live_send)
        .map(|entry| entry.id.clone());
    SurfaceAttachmentsView {
        session: session.to_string(),
        surface,
        writer,
        attachments,
    }
}

/// Keep the normalized invariant even if a persisted file was edited: the terminal surface
/// has at most one writer, and the structured surface has none.
fn normalize(sessions: &mut HashMap<String, SessionRecord>) {
    sessions.retain(|_, record| !record.terminal.is_empty() || !record.structured.is_empty());
    for record in sessions.values_mut() {
        let mut writer_seen = false;
        for entry in &mut record.terminal {
            if entry.live_send && !writer_seen {
                writer_seen = true;
            } else {
                entry.live_send = false;
            }
        }
        if !writer_seen {
            if let Some(first) = record.terminal.first_mut() {
                first.live_send = true;
            }
        }
        for entry in &mut record.structured {
            entry.live_send = false;
        }
    }
}

fn load_sessions(path: &Path) -> HashMap<String, SessionRecord> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut sessions = match serde_json::from_str::<HashMap<String, SessionRecord>>(&raw) {
        Ok(sessions) => sessions,
        Err(error) => {
            tracing::warn!(
                target: "http.surface",
                path = %path.display(),
                %error,
                "ignoring an unreadable surface attachment record"
            );
            return HashMap::new();
        }
    };
    normalize(&mut sessions);
    trim_sessions(&mut sessions);
    sessions
}

fn trim_sessions(sessions: &mut HashMap<String, SessionRecord>) {
    if sessions.len() <= MAX_SESSIONS {
        return;
    }
    let mut newest: Vec<(String, u64)> = sessions
        .iter()
        .map(|(session, record)| (session.clone(), record.updated_at_ms))
        .collect();
    newest.sort_by_key(|(_, updated_at_ms)| std::cmp::Reverse(*updated_at_ms));
    for (session, _) in newest.into_iter().skip(MAX_SESSIONS) {
        sessions.remove(&session);
    }
}

fn save_sessions(path: &Path, sessions: &HashMap<String, SessionRecord>) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec(sessions)?;
    crate::session::atomic_write(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writer_ids(view: &SurfaceAttachmentsView) -> Vec<&str> {
        view.attachments
            .iter()
            .filter(|entry| entry.live_send)
            .map(|entry| entry.id.as_str())
            .collect()
    }

    #[test]
    fn terminal_attachments_share_one_writer_that_takeover_moves() {
        let store = SurfaceAttachments::default();
        let first = store.attach(
            "s",
            SurfaceKind::Terminal,
            SurfaceClient::Web,
            "tab-a",
            false,
        );
        assert!(first.attachment.live_send);
        assert_eq!(
            first.view.writer.as_deref(),
            Some(first.attachment.id.as_str())
        );

        let second = store.attach(
            "s",
            SurfaceKind::Terminal,
            SurfaceClient::Tui,
            "tty-b",
            false,
        );
        assert!(!second.attachment.live_send);
        assert_eq!(second.view.attachments.len(), 2);
        assert_eq!(writer_ids(&second.view), vec![first.attachment.id.as_str()]);

        let taken = store.attach(
            "s",
            SurfaceKind::Terminal,
            SurfaceClient::Web,
            "tab-c",
            true,
        );
        assert!(taken.attachment.live_send);
        assert_eq!(writer_ids(&taken.view), vec![taken.attachment.id.as_str()]);
        assert_eq!(
            taken.view.writer.as_deref(),
            Some(taken.attachment.id.as_str())
        );
        assert_eq!(taken.view.attachments.len(), 3);

        let DetachOutcome::Detached(after) =
            store.detach("s", SurfaceKind::Terminal, &taken.attachment.id)
        else {
            panic!("the writer detaches");
        };
        assert_eq!(writer_ids(&after), vec![first.attachment.id.as_str()]);
        assert_eq!(after.attachments.len(), 2);
    }

    #[test]
    fn structured_attachments_take_many_readers_without_a_writer() {
        let store = SurfaceAttachments::default();
        let first = store.attach(
            "s",
            SurfaceKind::Structured,
            SurfaceClient::Web,
            "tab-a",
            true,
        );
        let second = store.attach(
            "s",
            SurfaceKind::Structured,
            SurfaceClient::Tui,
            "tty-b",
            true,
        );
        assert!(!first.attachment.live_send);
        assert!(!second.attachment.live_send);
        assert_eq!(second.view.writer, None);
        assert_eq!(second.view.attachments.len(), 2);
    }

    #[test]
    fn the_same_connection_reuses_its_attachment() {
        let store = SurfaceAttachments::default();
        let first = store.attach(
            "s",
            SurfaceKind::Terminal,
            SurfaceClient::Web,
            "tab-a",
            false,
        );
        let again = store.attach(
            "s",
            SurfaceKind::Terminal,
            SurfaceClient::Web,
            "tab-a",
            false,
        );
        assert_eq!(first.attachment.id, again.attachment.id);
        assert!(again.attachment.live_send);
        assert_eq!(again.view.attachments.len(), 1);
    }

    #[test]
    fn attachments_persist_and_reload_with_one_terminal_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("surface_attachments.json");
        let store = SurfaceAttachments::with_store(path.clone());
        let first = store.attach(
            "s",
            SurfaceKind::Terminal,
            SurfaceClient::Web,
            "tab-a",
            false,
        );
        let second = store.attach(
            "s",
            SurfaceKind::Terminal,
            SurfaceClient::Tui,
            "tty-b",
            true,
        );
        drop(store);

        let reloaded = SurfaceAttachments::with_store(path);
        let view = reloaded.view("s", SurfaceKind::Terminal);
        assert_eq!(view.attachments.len(), 2);
        assert_eq!(view.writer.as_deref(), Some(second.attachment.id.as_str()));
        assert_eq!(writer_ids(&view), vec![second.attachment.id.as_str()]);
        assert!(
            !view
                .attachments
                .iter()
                .find(|entry| entry.id == first.attachment.id)
                .unwrap()
                .live_send
        );
    }

    #[test]
    fn detaching_an_unknown_attachment_reports_it() {
        let store = SurfaceAttachments::default();
        let attach = store.attach(
            "s",
            SurfaceKind::Terminal,
            SurfaceClient::Web,
            "tab-a",
            false,
        );
        assert_eq!(
            store.detach("s", SurfaceKind::Terminal, "missing"),
            DetachOutcome::NotFound
        );
        assert_eq!(
            store.detach("other", SurfaceKind::Terminal, &attach.attachment.id),
            DetachOutcome::NotFound
        );
    }
}
