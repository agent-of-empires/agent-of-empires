//! Correction suggestions: what the user fixed after dictating. The same fix in two messages waits
//! in Settings to become one of My words.

use std::cmp::Reverse;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::words::{self, clean, now, same, MyWords};
use super::COMMON_WORDS;
use crate::session::config::{config_path, update_config, Config};
use crate::session::LoadSource;
use crate::util::secure_store::write_private;

const DAY_SECS: u64 = 24 * 60 * 60;
/// How long a fix made once is kept, and one that waits.
const ONCE_SECS: u64 = 30 * DAY_SECS;
const WAITING_SECS: u64 = 90 * DAY_SECS;
const MAX_ONCE: usize = 200;
const MAX_WAITING: usize = 50;
const MAX_DISMISSED: usize = 100;
/// In one message.
const MAX_FIXES: usize = 20;

/// Held from reading the file to writing it.
static STORE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// No `Debug` here and below, so nothing the user said can reach a log by accident.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Fix {
    heard: String,
    wanted: String,
}

impl Fix {
    fn is(&self, other: &Self) -> bool {
        same(&self.heard, &other.heard) && same(&self.wanted, &other.wanted)
    }

    fn cleaned(&self) -> Option<Self> {
        let heard = clean(&self.heard).ok()?;
        let wanted = clean(&self.wanted).ok()?;
        (heard != wanted).then_some(Self { heard, wanted })
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Noted {
    #[serde(flatten)]
    fix: Fix,
    /// In how many messages.
    times: u32,
    /// When it was last made, dismissed or brought back, in Unix seconds.
    last: u64,
    dismissed: bool,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Store {
    /// From `config.toml`.
    #[serde(skip)]
    off: bool,
    fixes: Vec<Noted>,
}

#[derive(Serialize)]
pub struct Shown {
    on: bool,
    /// Most often first.
    waiting: Vec<Waiting>,
    dismissed: Vec<Fix>,
}

#[derive(Serialize)]
struct Waiting {
    #[serde(flatten)]
    fix: Fix,
    times: u32,
}

/// What a Client needs to notice fixes, and to say that some wait.
#[derive(Serialize)]
pub struct Summary {
    on: bool,
    waiting: usize,
    /// Known words of more than one word: "pool" fixed in "pool request" means all of "pull request".
    phrases: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    On(bool),
    Dismiss(Fix),
    BringBack(Fix),
}

fn store_path() -> anyhow::Result<PathBuf> {
    Ok(crate::session::get_app_dir()?.join("speech-fixes.json"))
}

/// For the user, who has to mend the file or free the disk. The file can also be My words or `config.toml`.
pub fn trouble(error: &anyhow::Error) -> String {
    let source = error.downcast_ref::<LoadSource>();
    match source.map_or_else(store_path, |LoadSource(path)| Ok(path.clone())) {
        Ok(path) => format!(
            "Suggested words cannot be read or saved. Check {}",
            path.display()
        ),
        Err(_) => "Suggested words cannot be read or saved".into(),
    }
}

/// Forgets what is too old, and saves only if something changed.
fn with_store<T>(work: impl FnOnce(&mut Store, &MyWords, u64) -> T) -> anyhow::Result<T> {
    let _store = STORE.lock();
    let path = store_path()?;
    let mut store: Store = words::read(&path)?;
    store.off = !Config::load()?.speech.suggest_words;
    let before = store.clone();
    let now = now();
    store.forget_old(now);
    let result = work(&mut store, &words::load()?, now);
    if store != before {
        write_private(&path, &serde_json::to_vec_pretty(&store)?)?;
    }
    Ok(result)
}

pub fn shown() -> anyhow::Result<Shown> {
    with_store(|store, words, _| store.shown(words))
}

pub fn summary() -> anyhow::Result<Summary> {
    with_store(|store, words, _| Summary {
        on: !store.off,
        waiting: store.waiting(words).count(),
        phrases: words
            .all()
            .chain(COMMON_WORDS.iter().copied())
            .filter(|word| word.contains(' '))
            .map(String::from)
            .collect(),
    })
}

/// The fixes made in one message.
pub fn note(fixes: &[Fix]) -> anyhow::Result<()> {
    with_store(|store, words, now| store.note(fixes, words, now))
}

pub fn change(change: Change) -> anyhow::Result<Shown> {
    let (fix, dismissed) = match change {
        Change::On(on) => {
            let path = config_path()?;
            // A report under way is saved before the switch, and what it noted once is forgotten below.
            let store = STORE.lock();
            update_config(|config| config.speech.suggest_words = on)
                .map_err(|e| e.context(LoadSource(path)))?;
            drop(store);
            return shown();
        }
        Change::Dismiss(fix) => (fix, true),
        Change::BringBack(fix) => (fix, false),
    };
    with_store(|store, words, now| {
        store.dismiss(&fix, dismissed, now);
        store.shown(words)
    })
}

impl Store {
    /// While switched off, a fix made once is forgotten at once.
    fn forget_old(&mut self, now: u64) {
        let off = self.off;
        self.fixes.retain(|noted| {
            let kept = if noted.times > 1 {
                WAITING_SECS
            } else if off {
                return noted.dismissed;
            } else {
                ONCE_SECS
            };
            noted.dismissed || now.saturating_sub(noted.last) <= kept
        });
    }

    fn note(&mut self, fixes: &[Fix], words: &MyWords, now: u64) {
        if self.off {
            return;
        }
        // One that was added stays until here, so that Undo in Settings brings it back.
        self.fixes
            .retain(|noted| noted.dismissed || !words.settles(&noted.fix.heard, &noted.fix.wanted));
        let mut seen: Vec<Fix> = Vec::new();
        for fix in fixes.iter().take(MAX_FIXES).filter_map(Fix::cleaned) {
            if words.settles(&fix.heard, &fix.wanted) || seen.iter().any(|other| other.is(&fix)) {
                continue;
            }
            seen.push(fix.clone());
            match self.fixes.iter_mut().find(|noted| noted.fix.is(&fix)) {
                Some(noted) if noted.dismissed => {}
                Some(noted) => {
                    noted.times = noted.times.saturating_add(1);
                    noted.last = now;
                    // A capital can be only the start of a sentence.
                    if !starts_upper(&fix.wanted) || starts_upper(&noted.fix.wanted) {
                        noted.fix.wanted = fix.wanted;
                    }
                }
                None => self.fixes.push(Noted {
                    fix,
                    times: 1,
                    last: now,
                    dismissed: false,
                }),
            }
        }
        self.limit();
    }

    /// Drops the ones fixed least, and the oldest of the dismissed ones.
    fn limit(&mut self) {
        self.fixes.sort_by_key(|noted| {
            let times = if noted.dismissed { 0 } else { noted.times };
            Reverse((times, noted.last))
        });
        let (mut once, mut waiting, mut dismissed) = (0, 0, 0);
        self.fixes.retain(|noted| {
            let (count, most) = if noted.dismissed {
                (&mut dismissed, MAX_DISMISSED)
            } else if noted.times > 1 {
                (&mut waiting, MAX_WAITING)
            } else {
                (&mut once, MAX_ONCE)
            };
            *count += 1;
            *count <= most
        });
    }

    fn dismiss(&mut self, fix: &Fix, dismissed: bool, now: u64) {
        if let Some(noted) = self.fixes.iter_mut().find(|noted| noted.fix.is(fix)) {
            noted.dismissed = dismissed;
            noted.last = now;
        }
        self.limit();
    }

    fn waiting<'a>(&'a self, words: &'a MyWords) -> impl Iterator<Item = &'a Noted> {
        self.fixes.iter().filter(move |noted| {
            !noted.dismissed
                && noted.times > 1
                && !words.settles(&noted.fix.heard, &noted.fix.wanted)
        })
    }

    fn shown(&self, words: &MyWords) -> Shown {
        Shown {
            on: !self.off,
            waiting: self
                .waiting(words)
                .map(|noted| Waiting {
                    fix: noted.fix.clone(),
                    times: noted.times,
                })
                .collect(),
            dismissed: self
                .fixes
                .iter()
                .filter(|noted| noted.dismissed)
                .map(|noted| noted.fix.clone())
                .collect(),
        }
    }
}

fn starts_upper(text: &str) -> bool {
    text.chars().next().is_some_and(char::is_uppercase)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(heard: &str, wanted: &str) -> Fix {
        Fix {
            heard: heard.into(),
            wanted: wanted.into(),
        }
    }

    fn waiting(store: &Store, words: &MyWords) -> Vec<String> {
        let shown = store.shown(words).waiting.into_iter();
        shown
            .map(|Waiting { fix, times }| format!("{} > {} {times}", fix.heard, fix.wanted))
            .collect()
    }

    #[test]
    fn a_fix_waits_after_two_messages_until_it_is_settled_or_too_old() {
        let mut words = MyWords::default();
        let mut store = Store::default();
        let crown = fix("crown job", "Cron job");
        store.note(&[crown.clone(), crown.clone()], &words, 0);
        assert!(waiting(&store, &words).is_empty(), "one message");
        store.note(&[fix("Crown job", "cron job")], &words, ONCE_SECS);
        assert_eq!(waiting(&store, &words), ["crown job > cron job 2"]);

        store.dismiss(&crown, true, ONCE_SECS);
        store.note(std::slice::from_ref(&crown), &words, ONCE_SECS);
        assert!(waiting(&store, &words).is_empty(), "dismissed");
        store.dismiss(&crown, false, ONCE_SECS);
        assert_eq!(waiting(&store, &words), ["crown job > cron job 2"]);

        let saved = serde_json::json!({ "word": "cron job", "heard": ["crown job"] });
        words.set(serde_json::from_value(saved).unwrap()).unwrap();
        assert!(waiting(&store, &words).is_empty(), "one of My words");
        words.remove("cron job");
        assert_eq!(waiting(&store, &words).len(), 1, "Undo in Settings");

        store.note(&[fix("v test", "Vitest")], &words, ONCE_SECS);
        store.forget_old(2 * ONCE_SECS + 1);
        assert_eq!(store.fixes.len(), 1, "a single fix goes first");
        store.forget_old(ONCE_SECS + WAITING_SECS + 1);
        assert!(store.fixes.is_empty());
    }

    #[test]
    fn off_notices_nothing_and_a_full_list_drops_the_one_fixed_least() {
        let words = MyWords::default();
        let mut store = Store::default();
        for index in 0..=MAX_WAITING {
            let fix = fix(&format!("heard {index}"), "wanted");
            let times = if index == 7 { 2 } else { 3 };
            for _ in 0..times {
                store.note(std::slice::from_ref(&fix), &words, index as u64);
            }
        }
        let left = waiting(&store, &words);
        assert_eq!(left.len(), MAX_WAITING);
        assert!(!left.iter().any(|row| row.starts_with("heard 7 ")));

        store.note(&[fix("once", "ones")], &words, 0);
        store.off = true;
        store.forget_old(0);
        assert_eq!(store.fixes.len(), MAX_WAITING, "seen once");
        store.note(&[fix("heard 1", "wanted")], &words, 0);
        assert_eq!(waiting(&store, &words), left);
    }
}
