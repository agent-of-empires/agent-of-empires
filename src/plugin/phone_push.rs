//! Phone notifications a plugin asks for with `ui.notify`'s `push`. The host checks and caps the
//! request here; the Daemon's push sender applies the user's switches and delivers it.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

/// Requests one plugin may make in [`CAP_WINDOW`].
const CAP: usize = 10;
const CLEAR_CAP: usize = 10;
const CAP_WINDOW: Duration = Duration::from_secs(10 * 60);

/// A push service refuses a payload over 4 KB, and a lock screen shows a few lines.
const MAX_TITLE_CHARS: usize = 100;
const MAX_BODY_CHARS: usize = 240;
/// Of the title, so that the message itself still fits a phone's one line.
const MAX_NAME_CHARS: usize = 20;

/// Requests held for the sender; a sender further behind loses the oldest.
const QUEUE: usize = 64;

/// One choice a notification offers, without the signed token the sender mints per device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushActionSpec {
    pub action: String,
    pub title: String,
}

/// A text input a notification offers, for an answer typed on the device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushReplySpec {
    pub title: String,
    pub placeholder: String,
}

/// One notification for the user's devices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhonePush {
    pub plugin_id: String,
    pub title: String,
    pub body: String,
    /// Names the plugin, so one plugin's tag never replaces another's or a Session's notification.
    pub tag: String,
    /// The plugin's own push tag, before namespacing, carried back with a response.
    pub raw_tag: String,
    pub target: PushTarget,
    /// The Session the message is about, whatever a tap opens; a hidden one holds it back.
    pub session_id: Option<String>,
    /// Whether aoe's own screens show the message too; only then does their use hold the push back.
    pub toast: bool,
    /// Whether this push retracts a previous notification instead of showing one.
    pub clear: bool,
    /// Choices the notification offers.
    pub actions: Vec<PushActionSpec>,
    /// Text input the notification offers.
    pub reply: Option<PushReplySpec>,
}

/// What a tap opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushTarget {
    /// A dashboard path the host built.
    Page(String),
    /// An id the plugin named; it may not exist.
    Session(String),
    Dashboard,
}

impl PhonePush {
    pub fn new(
        plugin_id: &str,
        tag: &str,
        title: &str,
        body: Option<&str>,
        target: PushTarget,
    ) -> Self {
        Self {
            plugin_id: plugin_id.to_string(),
            title: title.to_string(),
            body: shorten(body.unwrap_or_default(), MAX_BODY_CHARS),
            // A plugin id has no colon, and no other tag starts with `plugin:`.
            tag: format!("plugin:{plugin_id}:{tag}"),
            raw_tag: tag.to_string(),
            session_id: match &target {
                PushTarget::Session(id) => Some(id.clone()),
                PushTarget::Page(_) | PushTarget::Dashboard => None,
            },
            target,
            toast: true,
            clear: false,
            actions: Vec::new(),
            reply: None,
        }
    }

    /// The title a device shows: it names the plugin, so the user knows which one to silence.
    pub fn device_title(&self, plugin_name: &str) -> String {
        let name = shorten(plugin_name, MAX_NAME_CHARS);
        shorten(&format!("{name}: {}", self.title.trim()), MAX_TITLE_CHARS)
    }
}

fn shorten(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max - 1).collect();
    format!("{}…", kept.trim_end())
}

#[derive(Default)]
struct Recent {
    /// When the plugin's requests in the window were made.
    times: VecDeque<Instant>,
    /// When a dropped one was last logged.
    warned: Option<Instant>,
}

pub(crate) struct PhonePushes {
    /// By plugin. Outlives a worker, so a restart does not reset the cap.
    recent: Mutex<HashMap<String, Recent>>,
    /// Separate, smaller cap for retract (clear) pushes.
    recent_clears: Mutex<HashMap<String, Recent>>,
    queue: broadcast::Sender<PhonePush>,
}

impl PhonePushes {
    pub(crate) fn new() -> Self {
        Self {
            recent: Mutex::new(HashMap::new()),
            recent_clears: Mutex::new(HashMap::new()),
            queue: broadcast::channel(QUEUE).0,
        }
    }

    /// Hands `push` to the sender; false when the plugin is over its cap and it was dropped.
    pub(crate) fn request(&self, push: PhonePush) -> bool {
        self.request_at(push, Instant::now())
    }

    fn request_at(&self, push: PhonePush, now: Instant) -> bool {
        let (cap, store) = if push.clear {
            (CLEAR_CAP, &self.recent_clears)
        } else {
            (CAP, &self.recent)
        };
        let over_cap = {
            let mut recent = store.lock().unwrap_or_else(|p| p.into_inner());
            let recent = recent.entry(push.plugin_id.clone()).or_default();
            let in_window = |at: &Instant| now.saturating_duration_since(*at) < CAP_WINDOW;
            recent.times.retain(in_window);
            if recent.times.len() < cap {
                recent.times.push_back(now);
                None
            } else {
                let log = !recent.warned.as_ref().is_some_and(in_window);
                if log {
                    recent.warned = Some(now);
                }
                Some(log)
            }
        };
        if let Some(log) = over_cap {
            if log {
                tracing::warn!(
                    target: "plugin.host", plugin = %push.plugin_id,
                    "phone notifications dropped: over {CAP} in {} minutes", CAP_WINDOW.as_secs() / 60
                );
            }
            return false;
        }
        // No receiver means push is off for the whole Daemon.
        _ = self.queue.send(push);
        true
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PhonePush> {
        self.queue.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(plugin_id: &str) -> PhonePush {
        PhonePush::new(plugin_id, "t", "Title", None, PushTarget::Dashboard)
    }

    #[test]
    fn a_plugin_over_its_cap_waits_for_the_window_and_leaves_others_alone() {
        let pushes = PhonePushes::new();
        let mut sent = pushes.subscribe();
        let start = Instant::now();
        for _ in 0..CAP {
            assert!(pushes.request_at(push("acme.a"), start));
            sent.try_recv().unwrap();
        }
        assert!(!pushes.request_at(push("acme.a"), start));
        assert!(sent.try_recv().is_err(), "a dropped request is not sent");
        assert!(pushes.request_at(push("acme.b"), start));
        assert!(pushes.request_at(push("acme.a"), start + CAP_WINDOW));
    }

    #[test]
    fn a_plugin_over_its_cap_is_logged_once_in_a_window() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(std::sync::Arc::new(log.reopen().unwrap()))
            .finish();
        let start = Instant::now();
        tracing::subscriber::with_default(subscriber, || {
            let pushes = PhonePushes::new();
            for at in [start, start + CAP_WINDOW / 2, start + CAP_WINDOW] {
                for plugin in ["acme.a", "acme.b"] {
                    for _ in 0..3 * CAP {
                        pushes.request_at(push(plugin), at);
                    }
                }
            }
        });
        let log = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(log.matches("dropped").count(), 4, "{log}");
    }

    #[test]
    fn long_text_is_cut_to_fit_a_push() {
        let long = "é".repeat(5000);
        let push = PhonePush::new("acme.a", "t", &long, Some(&long), PushTarget::Dashboard);
        let title = push.device_title(&long);
        for (text, max) in [(&title, MAX_TITLE_CHARS), (&push.body, MAX_BODY_CHARS)] {
            assert_eq!(text.chars().count(), max);
            assert!(text.ends_with('…'));
        }
        let name = format!("{}…: é", "é".repeat(MAX_NAME_CHARS - 1));
        assert!(title.starts_with(&name), "a long name leaves room");

        let short = PhonePush::new("acme.a", "t", "Hi", Some(" there\n"), PushTarget::Dashboard);
        assert_eq!(short.device_title("Desks"), "Desks: Hi");
        assert_eq!(short.body, "there");
    }
}
