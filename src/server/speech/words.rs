//! My words: the user's own list for their own Speech server. Its words go along as hints, and
//! what the server often hears instead of one is replaced in the text.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::anyhow;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use uuid::Uuid;

use super::{clean_hint, MAX_HINT_CHARS};
use crate::session::LoadSource;
use crate::util::secure_store::{check_path_security, write_private};

const MAX_WORDS: usize = 1000;
const MAX_HEARD: usize = 20;
/// How many saves of one word can still be undone.
const MAX_SAVES: usize = 20;
/// What My words may take of the room for hints; the rest is for what is on screen.
const MAX_HINTED_CHARS: usize = 400;
const MAX_HINTED: usize = 50;
/// Drafts arrive about every second, so the last use is kept only this precisely.
const USED_STEP_SECS: u64 = 3600;

/// Held from reading the list to writing it.
static LIST: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[derive(Clone, Serialize, Deserialize)]
struct Word {
    word: String,
    /// What is always replaced by it.
    heard: Vec<String>,
    /// When it was last in a text or edited, in Unix seconds.
    used: u64,
    /// What made it as it is, oldest first. Undo drops one, and the rest still count.
    #[serde(default)]
    saves: Vec<Save>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Save {
    id: Uuid,
    /// Its new name.
    word: Option<String>,
    added: Vec<String>,
    removed: Vec<String>,
    /// It made or renamed the word, or left it without texts, as a hint. Without such a save, the word goes with its
    /// last text.
    keeps: bool,
}

impl Save {
    /// All of a word in one save, which nobody can undo.
    fn whole(word: String, heard: Vec<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            word: Some(word),
            added: heard,
            removed: Vec::new(),
            keeps: true,
        }
    }
}

impl Word {
    /// Works out its name and texts from its saves.
    fn replay(&mut self) {
        self.heard.clear();
        for save in &self.saves {
            if let Some(word) = &save.word {
                self.word.clone_from(word);
            }
            self.heard.retain(|text| !has(&save.removed, text));
            for text in &save.added {
                if !has(&self.heard, text) {
                    self.heard.push(text.clone());
                }
            }
        }
        self.heard.retain(|text| *text != self.word);
    }

    /// Whether its saves still give its name and texts. The file can be from before Undo, or edited by hand.
    fn fits(&self) -> bool {
        let mut again = self.clone();
        again.replay();
        !self.saves.is_empty()
            && again.word == self.word
            && again.heard.len() == self.heard.len()
            && again.heard.iter().all(|text| has(&self.heard, text))
    }
}

/// Newest first.
#[derive(Default, Serialize, Deserialize)]
pub struct MyWords {
    words: Vec<Word>,
}

#[derive(Serialize)]
pub struct Shown {
    words: Vec<ShownWord>,
    /// How many of them go along as hints.
    hinted: usize,
    /// The save just made, if it changed anything.
    #[serde(skip_serializing_if = "Option::is_none")]
    saved: Option<Saved>,
}

#[derive(Serialize)]
struct ShownWord {
    word: String,
    heard: Vec<String>,
}

#[derive(Serialize)]
pub struct Saved {
    /// For [`MyWords::undo`].
    id: Uuid,
    /// The save made the word.
    new: bool,
}

#[derive(Deserialize)]
pub struct SaveWord {
    pub word: String,
    #[serde(default)]
    pub heard: Vec<String>,
    /// The word this one takes the place of.
    pub replaces: Option<String>,
    /// Its `heard` when the edit began: what another Client changed since then is kept.
    pub was: Option<Vec<String>>,
}

fn store_path() -> anyhow::Result<PathBuf> {
    Ok(crate::session::get_app_dir()?.join("speech-words.json"))
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn too_many() -> String {
    format!("A word can replace at most {MAX_HEARD} others")
}

/// Stops at the first difference, since a request can hold a long text.
pub(super) fn same(a: &str, b: &str) -> bool {
    a.chars()
        .flat_map(char::to_lowercase)
        .eq(b.chars().flat_map(char::to_lowercase))
}

fn has(texts: &[String], text: &str) -> bool {
    texts.iter().any(|known| same(known, text))
}

/// For the user, who has to mend the file or free the disk.
pub fn trouble() -> String {
    match store_path() {
        Ok(path) => format!("My words cannot be read or saved. Check {}", path.display()),
        Err(_) => "My words cannot be read or saved".into(),
    }
}

pub fn load() -> anyhow::Result<MyWords> {
    read(&store_path()?)
}

pub(super) fn read<T: DeserializeOwned + Default>(path: &Path) -> anyhow::Result<T> {
    parse(path).map_err(|e| e.context(LoadSource(path.to_path_buf())))
}

fn parse<T: DeserializeOwned + Default>(path: &Path) -> anyhow::Result<T> {
    check_path_security(path)?;
    match std::fs::read(path) {
        // The error itself can quote a word, and it is logged.
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| anyhow!("{} is damaged at line {}", path.display(), e.line())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

/// Saves what `change` did, unless it refused with a message for the user.
pub fn change(
    change: impl FnOnce(&mut MyWords) -> Result<Option<Saved>, String>,
) -> anyhow::Result<Result<Shown, String>> {
    let _list = LIST.lock();
    let mut list = load()?;
    let saved = match change(&mut list) {
        Ok(saved) => saved,
        Err(refused) => return Ok(Err(refused)),
    };
    list.save()?;
    Ok(Ok(Shown {
        saved,
        ..list.shown()
    }))
}

/// Replaces what the server heard instead of a word. Also returns the words for [`mark_used`].
pub fn apply(text: &str) -> anyhow::Result<(String, Vec<String>)> {
    // Without the lock, since a long text takes a while.
    let list = load()?;
    let (text, used) = list.replace(text);
    let now = now();
    let stale = used
        .into_iter()
        .map(|index| &list.words[index])
        .filter(|word| now.saturating_sub(word.used) >= USED_STEP_SECS)
        .map(|word| word.word.clone())
        .collect();
    Ok((text, stale))
}

/// Does nothing while the list is being saved, so slow saves cannot pile up; the next use counts too.
pub fn mark_used(words: &[String]) {
    let Some(_list) = LIST.try_lock() else {
        return;
    };
    let marked = load().and_then(|mut list| {
        let now = now();
        for word in &mut list.words {
            if words.contains(&word.word) {
                word.used = now;
            }
        }
        list.save()
    });
    if let Err(e) = marked {
        tracing::warn!(target: "http.api.speech", "last use of My words: {e:#}");
    }
}

impl MyWords {
    fn save(&self) -> anyhow::Result<()> {
        write_private(&store_path()?, &serde_json::to_vec_pretty(self)?)
    }

    pub fn shown(self) -> Shown {
        Shown {
            hinted: self.hints().len(),
            words: self
                .words
                .into_iter()
                .map(|Word { word, heard, .. }| ShownWord { word, heard })
                .collect(),
            saved: None,
        }
    }

    /// The words used last, as many as fit.
    pub fn hints(&self) -> Vec<String> {
        let mut words: Vec<_> = self.words.iter().collect();
        words.sort_by_key(|word| std::cmp::Reverse(word.used));
        let mut total = 0;
        let mut seen = std::collections::HashSet::new();
        words
            .into_iter()
            .map(|word| clean_hint(&word.word))
            .filter(|hint| seen.insert(hint.to_lowercase()))
            .take(MAX_HINTED)
            .take_while(|word| {
                total += word.chars().count();
                total <= MAX_HINTED_CHARS
            })
            .collect()
    }

    pub fn set(&mut self, request: SaveWord) -> Result<Option<Saved>, String> {
        if request.heard.len() > MAX_HEARD {
            return Err(too_many());
        }
        let word = clean(&request.word)?;
        let texts = request.heard.iter().map(|text| clean(text));
        let mut texts = texts.collect::<Result<Vec<_>, _>>()?;
        let old = request
            .replaces
            .map(|old| {
                self.words
                    .iter()
                    .position(|known| same(&known.word, &old))
                    .ok_or_else(|| format!("“{old}” is no longer in the list"))
            })
            .transpose()?;
        // Another Client can have added the same meanwhile, and Undo there must leave it.
        let mut typed = Vec::new();
        if let (Some(index), Some(was)) = (old, request.was) {
            let now = &self.words[index].heard;
            typed.extend(texts.iter().filter(|text| !has(&was, text)).cloned());
            texts.retain(|text| has(now, text) || !has(&was, text));
            texts.extend(now.iter().filter(|text| !has(&was, text)).cloned());
        }
        let mut heard: Vec<String> = Vec::new();
        for text in texts {
            if text != word && !has(&heard, &text) {
                heard.push(text);
            }
        }
        self.check(old, &word, &heard)?;
        let id = Uuid::new_v4();
        let Some(index) = old else {
            if self.words.len() >= MAX_WORDS {
                return Err(format!("The list is full, at {MAX_WORDS} words"));
            }
            let made = Save {
                id,
                ..Save::whole(word.clone(), heard.clone())
            };
            self.words.insert(
                0,
                Word {
                    word,
                    heard,
                    used: now(),
                    saves: vec![made],
                },
            );
            return Ok(Some(Saved { id, new: true }));
        };
        let known = &mut self.words[index];
        let is_new = |text: &&String| !has(&known.heard, text);
        let is_gone = |text: &&String| !has(&heard, text);
        let added = heard
            .iter()
            .filter(|text| is_new(text) || has(&typed, text));
        let renames = known.word != word;
        let save = Save {
            id,
            word: renames.then(|| word.clone()),
            added: added.cloned().collect(),
            removed: known.heard.iter().filter(is_gone).cloned().collect(),
            keeps: renames || heard.is_empty(),
        };
        let changed = renames || !save.removed.is_empty() || heard.iter().any(|text| is_new(&text));
        if changed || !save.added.is_empty() {
            if !known.fits() {
                known.saves = vec![Save::whole(known.word.clone(), known.heard.clone())];
            }
            known.saves.push(save);
        }
        // One more, for what the older ones add up to.
        if known.saves.len() > MAX_SAVES + 1 {
            let mut first = known.clone();
            first.saves.truncate(2);
            first.replay();
            known
                .saves
                .splice(..2, [Save::whole(first.word, first.heard)]);
        }
        known.word = word;
        known.heard = heard;
        known.used = now();
        Ok(changed.then_some(Saved { id, new: false }))
    }

    /// Whether the list can have this word, in the place of the one at `old`.
    fn check(&self, old: Option<usize>, word: &str, heard: &[String]) -> Result<(), String> {
        if heard.len() > MAX_HEARD {
            return Err(too_many());
        }
        for (index, known) in self.words.iter().enumerate() {
            if Some(index) == old {
                continue;
            }
            if same(&known.word, word) {
                return Err(format!("“{}” is already in the list", known.word));
            }
            if has(heard, &known.word) {
                let kept = &known.word;
                return Err(format!(
                    "“{kept}” is in the list, so “{word}” cannot replace it"
                ));
            }
            if let Some(text) = heard
                .iter()
                .map(String::as_str)
                .chain([word])
                .find(|text| has(&known.heard, text))
            {
                let word = &known.word;
                return Err(format!("“{text}” is already replaced by “{word}”"));
            }
        }
        Ok(())
    }

    pub(super) fn all(&self) -> impl Iterator<Item = &str> {
        self.words.iter().map(|word| word.word.as_str())
    }

    /// Whether `heard` is already replaced, or is itself another word of the list.
    pub(super) fn settles(&self, heard: &str, wanted: &str) -> bool {
        self.words.iter().any(|known| {
            has(&known.heard, heard) || (same(&known.word, heard) && !same(&known.word, wanted))
        })
    }

    pub fn remove(&mut self, word: &str) {
        self.words.retain(|known| !same(&known.word, word));
    }

    /// Takes one save back. It is gone then, so a repeat does nothing, and neither does a word made again know it.
    pub fn undo(&mut self, id: Uuid) -> Result<(), String> {
        let made = |word: &Word| word.saves.iter().any(|save| save.id == id) && word.fits();
        let Some(index) = self.words.iter().position(made) else {
            return Ok(());
        };
        let mut word = self.words[index].clone();
        let name = word.saves[0].word.take();
        word.saves.retain(|save| save.id != id);
        // The first one always has a name, for when a later name is taken back.
        if let Some(first) = word.saves.first_mut() {
            first.word = first.word.take().or(name);
        }
        word.replay();
        // Another Client can have changed only its capitals, which is not in a save.
        for text in &mut word.heard {
            let now = &self.words[index].heard;
            if let Some(now) = now.iter().find(|now| same(now, text)) {
                text.clone_from(now);
            }
        }
        if word.heard.is_empty() && !word.saves.iter().any(|save| save.keeps) {
            self.words.remove(index);
            return Ok(());
        }
        self.check(Some(index), &word.word, &word.heard)?;
        self.words[index] = word;
        Ok(())
    }

    /// The text with every replacement made, and the indices of the words in it.
    fn replace(&self, text: &str) -> (String, Vec<usize>) {
        // A word itself is looked for too, so "pull request" stays whole when it replaces "request".
        let mut wanted: Vec<(&str, usize, bool)> = Vec::new();
        for (index, word) in self.words.iter().enumerate() {
            wanted.extend(word.heard.iter().map(|heard| (heard.as_str(), index, true)));
            wanted.push((word.word.as_str(), index, false));
        }
        // Only a damaged file has empty texts, and those would match everywhere.
        wanted.retain(|(looked_for, index, _)| {
            !looked_for.is_empty() && !self.words[*index].word.is_empty()
        });
        wanted.sort_by_key(|(looked_for, _, replaced)| {
            std::cmp::Reverse((looked_for.chars().count(), *replaced))
        });

        let mut out = String::with_capacity(text.len());
        let mut used = Vec::new();
        let mut rest = text;
        let mut graphemes = text.graphemes(true);
        let mut passed = 0;
        let mut before = None;
        while let Some(next) = rest.chars().next() {
            let found = wanted.iter().find_map(|(looked_for, index, replaced)| {
                let len = starts_with_word(rest, before, looked_for)?;
                Some((len, *index, *replaced))
            });
            let (len, written) = match found {
                Some((len, index, replaced)) => {
                    used.push(index);
                    let written = if replaced {
                        self.words[index].word.as_str()
                    } else {
                        &rest[..len]
                    };
                    (len, written)
                }
                None => (next.len_utf8(), &rest[..next.len_utf8()]),
            };
            out.push_str(written);
            rest = &rest[len..];
            // As in `last_letter`, but reading a long run of marks only once.
            while passed < text.len() - rest.len() {
                let Some(grapheme) = graphemes.next() else {
                    break;
                };
                passed += grapheme.len();
                before = grapheme.chars().next();
            }
        }
        (out, used)
    }
}

/// One line without extra spaces, short enough for a hint.
pub(super) fn clean(text: &str) -> Result<String, String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if !text.chars().any(char::is_alphanumeric) || text.chars().any(char::is_control) {
        return Err("A word needs a letter or a digit".into());
    }
    if text.chars().count() > MAX_HINT_CHARS {
        return Err(format!("A word can have at most {MAX_HINT_CHARS} letters"));
    }
    Ok(text)
}

/// Whether a space ends a word in the script of `c`. Not so in Thai, Lao, Burmese, Khmer, Japanese
/// and Chinese.
fn in_spaced_word(c: char) -> bool {
    c.is_alphanumeric()
        && !matches!(c,
            '\u{0E00}'..='\u{0EFF}'
            | '\u{1000}'..='\u{109F}'
            | '\u{1780}'..='\u{17FF}'
            | '\u{3005}'..='\u{3007}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF66}'..='\u{FF9F}'
            | '\u{20000}'..='\u{3FFFF}')
}

/// Without the accents and marks that can follow it as characters of their own.
fn last_letter(text: &str) -> Option<char> {
    text.graphemes(true).next_back()?.chars().next()
}

fn is_hangul(c: char) -> bool {
    matches!(c,
        '\u{1100}'..='\u{11FF}'
        | '\u{3130}'..='\u{318F}'
        | '\u{A960}'..='\u{A97F}'
        | '\u{AC00}'..='\u{D7FF}')
}

/// The length of `wanted` at the start of `text`, in any case. Where words have spaces between them,
/// only as whole words.
fn starts_with_word(text: &str, before: Option<char>, wanted: &str) -> Option<usize> {
    let inside = |a: Option<char>, b: Option<char>| {
        a.is_some_and(in_spaced_word) && b.is_some_and(in_spaced_word)
    };
    if inside(before, text.chars().next()) {
        return None;
    }
    let mut rest = text;
    for want in wanted.chars() {
        if want == ' ' {
            let after = rest.trim_start();
            if after.len() == rest.len() {
                return None;
            }
            rest = after;
            continue;
        }
        let got = rest.chars().next()?;
        if got != want && !got.to_lowercase().eq(want.to_lowercase()) {
            return None;
        }
        rest = &rest[got.len_utf8()..];
    }
    let len = text.len() - rest.len();
    let last = last_letter(&text[..len]);
    // A Thai vowel or tone mark belongs to the letter before it.
    let whole = GraphemeCursor::new(len, text.len(), true)
        .is_boundary(text, 0)
        .unwrap_or(true);
    let next = rest.chars().next();
    // A Korean particle follows its word without a space.
    let ends = next.is_some_and(is_hangul) || !inside(last, next);
    (whole && ends).then_some(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(words: &[(&str, &[&str])]) -> MyWords {
        let mut list = MyWords::default();
        for (word, heard) in words {
            let heard = heard.iter().map(|text| text.to_string()).collect();
            let word = word.to_string();
            let request = SaveWord {
                word,
                heard,
                replaces: None,
                was: None,
            };
            list.set(request).unwrap();
        }
        list
    }

    #[test]
    fn undo_takes_back_only_what_its_own_save_made() {
        enum Step {
            Save(&'static [&'static str]),
            /// Its form was opened when the word had the first texts.
            Late(&'static [&'static str], &'static [&'static str]),
            InFile(&'static str),
            Undo(usize),
            Delete,
        }
        use Step::*;
        type Texts = &'static [&'static str];
        let cases: [(Option<Texts>, &[Step], Option<Texts>); 16] = [
            (None, &[Save(&["a"]), Undo(0)], None),
            // The older text goes elsewhere. The word was there before, or only as long as its saves.
            (
                Some(&["a"]),
                &[Save(&["a", "b"]), Save(&["b"]), Undo(0)],
                Some(&[]),
            ),
            (
                None,
                &[Save(&["a"]), Save(&["a", "b"]), Undo(0), Undo(1)],
                None,
            ),
            (
                Some(&[]),
                &[Save(&["a"]), Save(&["a", "b"]), Undo(0), Undo(1)],
                Some(&[]),
            ),
            // Kept as a hint elsewhere.
            (None, &[Save(&["a"]), Save(&[]), Undo(0)], Some(&[])),
            (
                None,
                &[Save(&["a"]), Save(&["a", "b"]), Undo(0)],
                Some(&["b"]),
            ),
            (
                Some(&["a", "b"]),
                &[Save(&["b", "c"]), Save(&["b", "c", "d"]), Undo(0)],
                Some(&["a", "b", "d"]),
            ),
            // Asked again, also after the same text or word was added again.
            (
                Some(&["a"]),
                &[
                    Save(&["b"]),
                    Save(&["b", "a"]),
                    Undo(1),
                    Undo(0),
                    Undo(1),
                    Undo(0),
                ],
                Some(&["a"]),
            ),
            (
                Some(&["a"]),
                &[Save(&["a", "b"]), Undo(0), Save(&["a", "b"]), Undo(0)],
                Some(&["a", "b"]),
            ),
            (
                None,
                &[Save(&["a"]), Undo(0), Save(&["a"]), Undo(0)],
                Some(&["a"]),
            ),
            (
                None,
                &[Save(&["a"]), Delete, Save(&["a"]), Undo(0)],
                Some(&["a"]),
            ),
            (
                Some(&["a"]),
                &[Save(&["a", "b"]), Save(&["A", "b"]), Undo(0)],
                Some(&["A"]),
            ),
            // Two browsers typed "b".
            (
                Some(&["a"]),
                &[Save(&["a", "b"]), Late(&["a"], &["a", "b", "c"]), Undo(0)],
                Some(&["a", "b", "c"]),
            ),
            (
                Some(&["a"]),
                &[Save(&["a", "b"]), Late(&["a"], &["a", "b"]), Undo(0)],
                Some(&["a", "b"]),
            ),
            (
                None,
                &[Save(&["a"]), InFile("b"), Undo(0)],
                Some(&["a", "b"]),
            ),
            (
                None,
                &[Save(&["a"]), InFile("b"), Save(&["a", "b", "c"]), Undo(1)],
                Some(&["a", "b"]),
            ),
        ];
        for (index, (before, steps, left)) in cases.into_iter().enumerate() {
            // As a file of before Undo has it.
            let words = before.map(|heard| json!({ "word": "Ratatui", "heard": heard, "used": 1 }));
            let file = json!({ "words": words.as_slice() });
            let mut list: MyWords = serde_json::from_value(file).unwrap();
            let mut ids = Vec::new();
            for step in steps {
                match step {
                    Save(heard) | Late(_, heard) => {
                        let replaces = list.words.first().map(|known| known.word.clone());
                        let was = if let Late(was, _) = step {
                            Some(was)
                        } else {
                            None
                        };
                        let request = json!({ "word": "Ratatui", "heard": heard, "replaces": replaces, "was": was });
                        let saved = list.set(serde_json::from_value(request).unwrap());
                        ids.push(saved.unwrap().map(|saved| saved.id));
                    }
                    InFile(text) => list.words[0].heard.push(text.to_string()),
                    Undo(save) => list.undo(ids[*save].unwrap()).unwrap(),
                    Delete => list.remove("Ratatui"),
                }
            }
            let now = list.words.first().map(|word| word.heard.clone());
            assert_eq!(json!(now), json!(left), "case {index}");
        }
    }

    #[test]
    fn undo_keeps_a_new_name_from_elsewhere_and_takes_back_only_its_own() {
        let mut list = MyWords::default();
        let save = |list: &mut MyWords, word: &str, heard: &[&str]| {
            let replaces = list.words.first().map(|known| known.word.clone());
            let request = json!({ "word": word, "heard": heard, "replaces": replaces });
            let saved = list.set(serde_json::from_value(request).unwrap());
            saved.unwrap().unwrap().id
        };
        let made = save(&mut list, "ratatui", &["ratty"]);
        save(&mut list, "ratatui", &["ratty", "rat tui"]);
        list.undo(made).unwrap();
        let capitals = save(&mut list, "Ratatui", &["rat tui"]);
        list.undo(capitals).unwrap();
        assert_eq!(list.words[0].word, "ratatui");

        list.remove("ratatui");
        let made = save(&mut list, "Ratatui", &["ratty"]);
        save(&mut list, "Ratatouille", &["ratty"]);
        list.undo(made).unwrap();
        assert_eq!(list.words[0].word, "Ratatouille");
        assert!(list.words[0].heard.is_empty());
    }

    #[test]
    fn the_last_20_saves_of_a_word_can_be_undone_and_older_ones_stay() {
        let mut list = list(&[("Ratatui", &["0"])]);
        let mut ids = Vec::new();
        for text in 1..MAX_SAVES + 5 {
            let request = json!({ "word": "Ratatui", "heard": [text.to_string(), "kept"], "replaces": "Ratatui" });
            let saved = list.set(serde_json::from_value(request).unwrap());
            ids.push(saved.unwrap().unwrap().id);
        }
        // Each save put its number in the place of the one before.
        let first = ids.len() - MAX_SAVES;
        for save in [first - 1, first, ids.len() - 1] {
            list.undo(ids[save]).unwrap();
        }
        assert_eq!(
            list.words[0].heard,
            [
                "kept".to_string(),
                first.to_string(),
                (MAX_SAVES + 3).to_string()
            ]
        );
    }

    #[test]
    fn a_save_names_itself_only_when_it_changed_something() {
        let mut list = list(&[("Ratatui", &["rat a two ease"])]);
        // All three read the word before any of them saved.
        for (added, changed) in [("ratty", true), ("Ratty", false), ("rata tooy", true)] {
            let request = json!({ "word": "Ratatui", "heard": ["rat a two ease", added],
                "replaces": "Ratatui", "was": ["rat a two ease"] });
            let saved = list.set(serde_json::from_value(request).unwrap()).unwrap();
            assert_eq!(
                saved.map(|saved| saved.new),
                changed.then_some(false),
                "{added}"
            );
        }
    }

    #[test]
    fn only_whole_words_are_replaced() {
        let list = list(&[
            ("pull request", &["pool request", "request pool", "request"]),
            ("Clippy", &["clippie", "clippy"]),
            ("kubectl", &["cube control"]),
            ("C++", &["see plus plus"]),
            ("拉取请求", &["提取请求"]),
            ("queue", &["คิว"]),
            ("rebase", &["리베이스"]),
            ("coffee", &["cafe\u{301}"]),
        ]);
        for (said, wanted) in [
            (
                "Pool  request's checks, then the connection pool.",
                "pull request's checks, then the connection pool.",
            ),
            ("a pull request", "a pull request"),
            ("run clippy or Clippie", "run Clippy or Clippy"),
            (
                "cube controls, icecube control",
                "cube controls, icecube control",
            ),
            ("see plus plus, C++", "C++, C++"),
            ("größe cube control", "größe kubectl"),
            ("请看提取请求的评论", "请看拉取请求的评论"),
            ("请用cube control部署", "请用kubectl部署"),
            ("ดูคิวนี้ คิว่า", "ดูqueueนี้ คิว่า"),
            ("리베이스를 cube control은", "rebase를 kubectl은"),
            ("프리베이스 cube controls", "프리베이스 cube controls"),
            (
                "cafe\u{301}s cafe\u{301}clippie clippie",
                "cafe\u{301}s cafe\u{301}clippie Clippy",
            ),
        ] {
            assert_eq!(list.replace(said).0, wanted);
        }
        let marked = format!("a{}", "\u{301}".repeat(10_000));
        assert_eq!(
            list.replace(&format!("{marked}clippie clippie")).0,
            format!("{marked}clippie Clippy")
        );
        let damaged: MyWords = serde_json::from_value(serde_json::json!({ "words": [
            { "word": "kubectl", "heard": ["", "cube control"], "used": 0 },
            { "word": "", "heard": ["run"], "used": 0 },
        ] }))
        .unwrap();
        assert_eq!(damaged.replace("run cube control").0, "run kubectl");
    }

    #[test]
    fn the_words_used_last_go_along_as_hints() {
        // Long words stop at 400 characters, short ones at 50 words.
        for (start, hinted) in [("wordword", 36), ("", 50)] {
            let names: Vec<_> = (0..200).map(|n| format!("{start}{n:03}")).collect();
            let nothing: &[&str] = &[];
            let words: Vec<_> = names.iter().map(|name| (name.as_str(), nothing)).collect();
            let mut list = list(&words);
            for word in &mut list.words {
                word.used = u64::from(word.word == names[7]);
            }
            let hints = list.hints();
            assert_eq!((hints.len(), &hints[0]), (hinted, &names[7]));
        }
        // Both are sent as "alpha beta".
        assert_eq!(
            list(&[("alpha[beta", &[]), ("alpha beta", &[])])
                .hints()
                .len(),
            1
        );
    }

    #[test]
    fn a_word_or_a_misheard_text_is_in_the_list_once() {
        let mut list = list(&[("Clippy", &["clippie"]), ("kubectl", &["cube control"])]);
        let mut save = |word: &str, heard: &str, replaces: Option<&str>| {
            list.set(SaveWord {
                word: word.into(),
                heard: vec![heard.into()],
                replaces: replaces.map(Into::into),
                was: None,
            })
        };
        assert!(save("clippy", "klippy", None).is_err());
        assert!(save("Clip", "Cube Control", None).is_err());
        assert!(save("Clip", "...", None).is_err());
        assert!(save("rebase", "KUBECTL", None).is_err());
        assert!(save("Cube control", "cubes", None).is_err());
        assert!(save("clippy", "klippy", Some("Clippy")).is_ok());
        assert!(save("Clip", "klip", Some("deleted elsewhere")).is_err());

        // Counted before the texts are compared, which takes long for thousands of them.
        let request = SaveWord {
            word: "merge".into(),
            heard: vec!["murge".into(); MAX_HEARD + 1],
            replaces: None,
            was: None,
        };
        assert!(list.set(request).is_err());
    }
}
