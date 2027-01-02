//! Files sent with a prompt that the agent cannot take inline. They lie in the Session's worktree,
//! which a sandbox mounts too, until the Session is deleted.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use anyhow::Result;
use percent_encoding::{percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use super::AnchoredDir;
use crate::acp::event_store::AttachmentBlob;
use crate::git::GitWorktree;

pub(crate) const DIR: &str = ".aoe-attachments";
/// No attachment is larger.
pub const MAX_BYTES: usize = 10 * 1024 * 1024;
/// The dashboard shows the first 200 characters of a refusal.
pub const NOT_SAVED: &str =
    "AoE could not put the attached files where the agent can read them. Check the project \
     folder's free space and permissions, and the Sandbox. Then send the files again. The daemon \
     log has the cause.";
/// Names the Session and the file that a numbered directory was made for.
pub(crate) const MARKER: &str = ".gitignore";
const MARKER_START: &str = "# Attached in session ";
/// Held while a file is written, so that it doesn't count as changed before it is whole.
static WRITING: Mutex<()> = Mutex::new(());

/// The files of one prompt, deleted again unless they are kept.
pub struct SavedFiles {
    worktree: AnchoredDir,
    agent_root: PathBuf,
    /// Relative to the worktree, by attachment id.
    paths: HashMap<String, PathBuf>,
}

impl SavedFiles {
    /// Each attachment's id, with the path of its file for the host and for the agent.
    pub fn places(&self) -> impl Iterator<Item = (&str, PathBuf, PathBuf)> + '_ {
        self.paths.iter().map(|(id, path)| {
            let host = self.worktree.path().join(path);
            (id.as_str(), host, self.agent_root.join(path))
        })
    }

    /// Keeps the files until the Session is deleted, and returns their directories.
    pub fn keep(mut self) -> Numbers {
        let paths = std::mem::take(&mut self.paths);
        let dirs = paths.values().filter_map(|path| path.parent());
        dirs.filter_map(|dir| Some((number(dir)?, created(&self.worktree, dir))))
            .collect()
    }
}

impl Drop for SavedFiles {
    fn drop(&mut self) {
        for path in self.paths.values() {
            _ = discard(&self.worktree, path);
        }
    }
}

/// A folder where a Session's files were saved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachmentRoot {
    /// The linked worktree that the folder is in, or the folder itself.
    checkout: PathBuf,
    /// The folder's path in `checkout`.
    path: PathBuf,
    /// The linked worktree's directory in the repository, which says where the worktree is now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admin: Option<PathBuf>,
    /// The Session's numbered directories, to know them when their markers can't be read.
    #[serde(default, skip_serializing_if = "Numbers::is_empty")]
    pub numbers: Numbers,
}

/// Each directory with the time it was created, where the file system keeps that: once it is gone,
/// another Session can get its number.
pub type Numbers = BTreeMap<u32, Option<SystemTime>>;

/// What failed, with the path that it is about.
type Failure = (PathBuf, anyhow::Error);

impl AttachmentRoot {
    /// Fails where the Session's deletion could not look for files again.
    pub fn new(folder: &Path) -> Result<Self> {
        let folder = folder.canonicalize()?;
        numbered(&AnchoredDir::open_traversal(&folder)?)?;
        let mut dirs = folder.ancestors();
        let linked = dirs.find_map(|dir| Some((dir, linked_worktree(dir)?)));
        let (checkout, admin) = linked.unzip();
        let checkout = checkout.unwrap_or(&folder).to_path_buf();
        let path = folder.strip_prefix(&checkout)?.to_path_buf();
        Ok(Self {
            checkout,
            path,
            admin,
            numbers: Numbers::new(),
        })
    }

    pub fn same_folder(&self, other: &Self) -> bool {
        (&self.checkout, &self.path, &self.admin) == (&other.checkout, &other.path, &other.admin)
    }

    /// Removes the files that the Session saved here, and nothing else that was put there. What
    /// fails stays as it was, for the next try.
    pub(crate) fn remove(&self, session_id: &str) -> Result<(), Failure> {
        // The worktree moves when another Session in it gets a project.
        let now = match &self.admin {
            Some(admin) => {
                GitWorktree::worktree_of(admin).map_err(|e| (admin.join("gitdir"), e))?
            }
            None => None,
        };
        let folder = now.as_ref().unwrap_or(&self.checkout).join(&self.path);
        remove_from(&folder, session_id, &self.numbers)
    }
}

/// Saves each file in a numbered directory of its own: with an id in the path, Codex often opened
/// the first file of that type it found instead. `agent_root` is the worktree's path for the agent.
pub fn save(
    worktree: AnchoredDir,
    agent_root: PathBuf,
    session_id: &str,
    files: &[AttachmentBlob],
) -> Result<SavedFiles> {
    let mut saved = SavedFiles {
        worktree,
        agent_root,
        paths: HashMap::new(),
    };
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    for file in files {
        let name = file_name(file.name.as_deref());
        let (path, mut copy) = create(&saved.worktree, session_id, &name, &file.data)?;
        saved.paths.insert(file.id.clone(), path);
        copy.write_all(&file.data)?;
    }
    Ok(saved)
}

/// Makes the next numbered directory, with the marker and an empty file for `data`. A directory
/// that exists is never used, whatever is in it.
fn create(
    worktree: &AnchoredDir,
    session_id: &str,
    name: &str,
    data: &[u8],
) -> Result<(PathBuf, File)> {
    let files = worktree.create_child(Path::new(DIR))?;
    let mut number = 0;
    loop {
        number += 1;
        let dir = PathBuf::from(number.to_string());
        if files.entry_stat(&dir)?.is_some() {
            continue;
        }
        files.ensure_dir(&dir)?;
        // `None` when another Session took the number just now.
        let Some(mut marker) = files.create_new_regular(&dir.join(MARKER))? else {
            continue;
        };
        let text = marker_text(session_id, name, data);
        let marked = marker.write_all(text.as_bytes()).map_err(Into::into);
        let path = Path::new(DIR).join(&dir).join(name);
        match marked.and_then(|()| files.create_new_regular(&dir.join(name))) {
            Ok(Some(copy)) => return Ok((path, copy)),
            // Only the marker goes: a file that is there now is not ours.
            other => {
                _ = discard(worktree, &path.with_file_name(MARKER));
                other?;
            }
        }
    }
}

/// Git hides only the marker and the file, and shows what an agent puts beside them. The size and
/// the hash tell whether the file is still the one that was saved.
fn marker_text(session_id: &str, name: &str, data: &[u8]) -> String {
    let hash = Sha256::digest(data);
    let hash: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    let (head, size) = (marker_head(session_id), data.len());
    format!("{head}{size} bytes, SHA-256 {hash}\n/{MARKER}\n/{name}\n")
}

fn marker_head(session_id: &str) -> String {
    format!("{MARKER_START}{session_id}: ")
}

/// The Session that a marker names.
fn marked_session(marker: &[u8]) -> Option<&str> {
    // What an agent added below doesn't count.
    let line = marker.split(|byte| *byte == b'\n').next()?;
    let text = std::str::from_utf8(line).ok()?;
    let (session_id, _) = text.strip_prefix(MARKER_START)?.split_once(": ")?;
    Some(session_id)
}

/// The file that this Session's marker names.
fn marked_file(marker: &[u8], session_id: &str) -> Option<String> {
    let text = std::str::from_utf8(marker).ok()?;
    let text = text.strip_prefix(&marker_head(session_id))?;
    let (saved, name) = text.split_once(&format!("\n/{MARKER}\n/"))?;
    let name = name.strip_suffix('\n')?;
    // A line that was added would hide something else.
    let (size, hash) = saved.split_once(" bytes, SHA-256 ")?;
    let hashed = hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    let whole = size.parse::<usize>().is_ok() && hashed && name == file_name(Some(name));
    whole.then(|| name.to_string())
}

/// The end of `name`, without what a path or a shell treats specially. Composed, as git on macOS
/// compares names.
fn file_name(name: Option<&str>) -> String {
    let name: Vec<char> = name
        .unwrap_or_default()
        .nfc()
        .map(|c| match c {
            '.' | '_' | '-' => c,
            c if c.is_alphanumeric() => c,
            _ => '-',
        })
        .collect();
    let end: String = name[name.len().saturating_sub(60)..].iter().collect();
    // A leading dot could make it the marker.
    match end.trim_start_matches(['.', '-']) {
        "" => "file".to_string(),
        end => end.to_string(),
    }
}

/// Also escapes brackets, which would end the Markdown link that an agent makes of it.
pub(crate) fn file_uri(path: &Path) -> String {
    const PATH: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    format!(
        "file://{}",
        percent_encode(path.as_os_str().as_encoded_bytes(), PATH)
    )
}

/// The files' names as saved. No backtick, bracket or line break is left in them.
pub(crate) fn names(files: &[AttachmentBlob]) -> Vec<String> {
    let names = files.iter().map(|file| file_name(file.name.as_deref()));
    names.collect()
}

/// For the agent, in place of files that could not be saved. Unless told not to, Codex took
/// another file.
pub fn missing_note(files: &[AttachmentBlob]) -> String {
    format!(
        "\n\n[Attached, but not readable for you, because saving failed: {}. \
         Tell the user, and don't use another file instead.]",
        names(files).join(", ")
    )
}

/// Removes the files that the Session saved in `folder`. `numbers` are its directories there.
fn remove_from(folder: &Path, session_id: &str, numbers: &Numbers) -> Result<(), Failure> {
    let listed = |error| (folder.join(DIR), error);
    let Some(worktree) = AnchoredDir::find(folder).map_err(listed)? else {
        return Ok(());
    };
    let mut result = Ok(());
    for dir in numbered(&worktree).map_err(listed)? {
        let marker = dir.join(MARKER);
        let known = number(&dir).and_then(|number| numbers.get(&number));
        let own = known.is_some_and(|known| {
            let now = created(&worktree, &dir);
            known.is_none() || now.is_none() || *known == now
        });
        let removed = match saved_file(&worktree, &dir) {
            Ok(Saved::File(name, text)) if marked_session(&text) == Some(session_id) => {
                let file = dir.join(name);
                match is_unchanged(&worktree, &file, session_id, &text) {
                    Ok(true) => discard(&worktree, &file),
                    // Without its marker, git shows the changed file.
                    Ok(false) => discard(&worktree, &marker),
                    Err(error) => Err((file, error)),
                }
            }
            Ok(Saved::Altered(_)) if own => Err((marker, anyhow::anyhow!("the marker changed"))),
            Err(error) if own => Err((marker, error)),
            _ => continue,
        };
        let named = removed.map_err(|(file, error)| (folder.join(file), error));
        result = named.and(result);
    }
    result
}

/// What a directory's marker says.
enum Saved {
    /// The saved file's name, and the marker.
    File(String, Vec<u8>),
    /// The marker, which can still hide a file from git.
    Altered(Vec<u8>),
    Unmarked,
}

fn saved_file(worktree: &AnchoredDir, dir: &Path) -> Result<Saved> {
    let path = dir.join(MARKER);
    // Its start names the Session, however much an agent added.
    let mut text = Vec::new();
    if let Some(file) = worktree.open_regular(&path, usize::MAX)? {
        file.take(64 * 1024).read_to_end(&mut text)?;
    }
    let name = marked_session(&text).and_then(|session_id| marked_file(&text, session_id));
    Ok(match name {
        Some(name) => Saved::File(name, text),
        None if worktree.regular_lookup(&path)?.is_some() => Saved::Altered(text),
        None => Saved::Unmarked,
    })
}

/// Whether the file is still the one that was saved.
fn is_unchanged(
    worktree: &AnchoredDir,
    file: &Path,
    session_id: &str,
    marker: &[u8],
) -> Result<bool> {
    let name = file.file_name().and_then(|name| name.to_str());
    let data = worktree.read_regular(file, MAX_BYTES)?;
    let text = data.map(|data| marker_text(session_id, name.unwrap_or_default(), &data));
    Ok(text.is_some_and(|text| text.as_bytes() == marker))
}

/// The files in `folder` that were changed, whichever Session saved them and wherever an agent
/// moved them with their marker. Git hides them. One that can't be read counts as changed.
pub(crate) fn changed(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut changed = Vec::new();
    let Some(worktree) = AnchoredDir::find(folder)? else {
        return Ok(changed);
    };
    // First, because it can take a while in a large checkout.
    let mut moved = moved(worktree.path());
    moved.retain(|dir| worktree.regular_exists(&dir.join(MARKER)));
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut dirs = directories(&worktree)?;
    dirs.extend(moved);
    for dir in dirs {
        let ours = dir.parent() == Some(DIR.as_ref());
        let (name, marker) = match saved_file(&worktree, &dir) {
            Ok(Saved::File(name, marker)) => (name, marker),
            // Any other directory can have a `.gitignore` of its own.
            Ok(Saved::Altered(marker)) => {
                if (ours && number(&dir).is_some()) || marked_session(&marker).is_some() {
                    changed.push(dir.join(MARKER));
                }
                continue;
            }
            Err(error) if ours => return Err(error),
            Ok(Saved::Unmarked) | Err(_) => continue,
        };
        let session_id = marked_session(&marker).unwrap_or_default();
        let file = dir.join(name);
        // One that is gone is nothing to lose.
        if worktree.regular_lookup(&file)?.is_some()
            && !is_unchanged(&worktree, &file, session_id, &marker).unwrap_or(false)
        {
            changed.push(file);
        }
    }
    Ok(changed)
}

/// The directories elsewhere in `folder` that may hold a marker. `git status` doesn't name those
/// in an ignored directory or in another repository. Like git, skips what it can't read.
fn moved(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut left = vec![PathBuf::new()];
    while let Some(dir) = left.pop() {
        let path = folder.join(&dir);
        // Another worktree in it has Sessions of its own.
        if !dir.as_os_str().is_empty() && linked_worktree(&path).is_some() {
            continue;
        }
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_dir && name != ".git" {
                left.push(dir.join(name));
            } else if !is_dir && name == MARKER && dir.parent() != Some(DIR.as_ref()) {
                found.push(dir.clone());
            }
        }
    }
    found
}

/// The directory in the repository of the linked worktree that `dir` is the top of.
fn linked_worktree(dir: &Path) -> Option<PathBuf> {
    let admin = GitWorktree::linked_admin(dir)?;
    // A submodule has one too, and may be in a linked worktree.
    GitWorktree::find_main_repo_from_worktree_gitdir(&admin)?;
    Some(admin)
}

/// When a directory was created, also one that can't be opened.
fn created(worktree: &AnchoredDir, dir: &Path) -> Option<SystemTime> {
    let found = worktree.path().join(dir).symlink_metadata().ok()?;
    found.created().ok()
}

/// The number of a directory, unless it has another name.
fn number(dir: &Path) -> Option<u32> {
    dir.file_name()?.to_str()?.parse().ok()
}

/// The directories in `worktree` where a file can have been saved, also another Session's or one
/// that can't be read.
fn numbered(worktree: &AnchoredDir) -> Result<Vec<PathBuf>> {
    let mut dirs = directories(worktree)?;
    dirs.retain(|dir| number(dir).is_some());
    Ok(dirs)
}

fn directories(worktree: &AnchoredDir) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    if worktree.directory_modified(Path::new(DIR))?.is_none() {
        return Ok(dirs);
    }
    for name in worktree.read_dir_complete(Path::new(DIR), usize::MAX)? {
        let dir = Path::new(DIR).join(name);
        if !matches!(worktree.directory_modified(&dir), Ok(None)) {
            dirs.push(dir);
        }
    }
    Ok(dirs)
}

/// Removes a saved file with its marker. The directories stay while anything else is in them.
fn discard(worktree: &AnchoredDir, path: &Path) -> Result<(), Failure> {
    for file in [path.to_path_buf(), path.with_file_name(MARKER)] {
        worktree.remove_file(&file).map_err(|error| (file, error))?;
    }
    for dir in path.ancestors().skip(1).take(2) {
        _ = worktree.remove_empty_dir(dir);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn try_save(repo: &Path, session_id: &str, name: Option<&str>) -> Result<SavedFiles> {
        let file = AttachmentBlob {
            id: "id".into(),
            kind: crate::daemon::PromptAttachmentKind::Resource,
            mime_type: "application/zip".into(),
            name: name.map(str::to_string),
            data: b"cells".to_vec(),
        };
        save(AnchoredDir::open(repo)?, repo.into(), session_id, &[file])
    }

    pub(crate) fn save_in(repo: &Path, session_id: &str, name: Option<&str>) -> PathBuf {
        let saved = try_save(repo, session_id, name).unwrap();
        let path = saved.places().next().unwrap().1;
        saved.keep();
        path
    }

    #[test]
    fn a_saved_file_stays_out_of_git() {
        let repo = tempfile::tempdir().unwrap();
        let git = git2::Repository::init(repo.path()).unwrap();
        // Not what the developer's own configuration ignores.
        let none = repo.path().join(".git/none");
        std::fs::write(&none, "").unwrap();
        let mut config = git.config().unwrap();
        config
            .set_str("core.excludesFile", none.to_str().unwrap())
            .unwrap();
        for (name, expected) in [
            (Some("../../Q3 (final).xlsx"), "1/Q3--final-.xlsx"),
            (Some(MARKER), "2/gitignore"),
            (None, "3/file"),
            (Some("re\u{301}sume\u{301}.pdf"), "4/r\u{e9}sum\u{e9}.pdf"),
        ] {
            let saved = save_in(repo.path(), "session", name);
            assert_eq!(saved, repo.path().join(DIR).join(expected));
            assert_eq!(std::fs::read(saved).unwrap(), b"cells");
        }
        // What an agent puts beside one shows up, so its worktree is not deleted unnoticed.
        std::fs::write(repo.path().join(DIR).join("1/out.csv"), "agent").unwrap();
        let mut options = git2::StatusOptions::new();
        options.include_untracked(true).recurse_untracked_dirs(true);
        let shown = git.statuses(Some(&mut options)).unwrap();
        let shown: Vec<_> = shown
            .iter()
            .map(|entry| entry.path().unwrap().to_string())
            .collect();
        assert_eq!(shown, [".aoe-attachments/1/out.csv"]);
    }

    #[test]
    fn only_the_sessions_own_files_are_written_and_deleted() {
        let repo = tempfile::tempdir().unwrap();
        let name = Some("a.csv");
        drop(try_save(repo.path(), "session", name).unwrap());
        assert!(!repo.path().join(DIR).exists(), "the prompt was not sent");

        // What an agent put there, also under a number and beside a file it got.
        let files = repo.path().join(DIR);
        std::fs::create_dir_all(files.join("1")).unwrap();
        std::fs::write(files.join("1/a.csv"), "agent").unwrap();
        save_in(repo.path(), "session", name);
        std::fs::write(files.join("2/out.csv"), "agent").unwrap();
        save_in(repo.path(), "other", name);
        // Asked to fill in a column, it changes the file it got.
        std::fs::write(save_in(repo.path(), "session", name), "edits").unwrap();
        // One from a sandbox can be closed to AoE.
        let closed = files.join("5");
        std::fs::create_dir(&closed).unwrap();
        let set_mode = |path: &Path, mode| {
            // Root reads and removes them all the same.
            _ = std::fs::set_permissions(path, PermissionsExt::from_mode(mode));
        };
        set_mode(&closed, 0);

        let mut root = AttachmentRoot::new(repo.path()).unwrap();
        root.numbers = [2, 4, 6, 7].map(|number| (number, None)).into();
        // Neither says that the file was changed, so the Session stays for another try.
        for whole_folder in [false, true] {
            let file = save_in(repo.path(), "session", name);
            let path = match whole_folder {
                true => file.parent().unwrap(),
                false => &file,
            };
            set_mode(path, 0);
            let removed = root.remove("session");
            set_mode(path, 0o700);
            let named = match whole_folder {
                true => &file.with_file_name(MARKER),
                false => &file,
            };
            let named = named.strip_prefix(repo.path()).unwrap();
            let named = removed.is_err_and(|(path, _)| path.ends_with(named));
            assert!(named || nix::unistd::geteuid().is_root());
        }
        // An altered marker still hides the file, so that isn't deleted either.
        let marker = save_in(repo.path(), "session", name).with_file_name(MARKER);
        let text = std::fs::read_to_string(&marker).unwrap();
        let added = text.replace("/.gitignore", "*.tmp\n/.gitignore");
        let cut = text.replace("SHA-256 ", "");
        for altered in ["/a.csv\n", &added, &cut] {
            std::fs::write(&marker, altered).unwrap();
            let (path, _) = root.remove("session").unwrap_err();
            assert!(path.ends_with(marker.strip_prefix(repo.path()).unwrap()));
        }
        std::fs::remove_dir_all(marker.parent().unwrap()).unwrap();
        root.remove("session").unwrap();
        set_mode(&closed, 0o700);
        for (path, expected) in [
            ("1/a.csv", Some("agent")),
            ("2/a.csv", None),
            ("2/out.csv", Some("agent")),
            ("3/a.csv", Some("cells")),
            ("4/a.csv", Some("edits")),
            ("4/.gitignore", None),
        ] {
            let left = std::fs::read_to_string(files.join(path)).ok();
            assert_eq!(left.as_deref(), expected, "{path}");
        }
        assert!(!files.join("6").exists() && !files.join("7").exists());
    }

    #[test]
    fn another_sessions_directory_with_a_freed_number_is_left_alone() {
        if nix::unistd::geteuid().is_root() {
            return; // root reads every marker
        }
        let repo = tempfile::tempdir().unwrap();
        let mut root = AttachmentRoot::new(repo.path()).unwrap();
        for name in ["a.csv", "b.csv"] {
            let saved = try_save(repo.path(), "session", Some(name)).unwrap();
            root.numbers.extend(saved.keep());
        }
        let [first, second] = ["1", "2"].map(|dir| repo.path().join(DIR).join(dir));
        let set_mode = |dir: &Path, mode| {
            std::fs::set_permissions(dir, PermissionsExt::from_mode(mode)).unwrap();
        };
        set_mode(&second, 0);
        let (path, _) = root.remove("session").unwrap_err();
        assert!(path.ends_with("2/.gitignore") && !first.exists());

        let others = save_in(repo.path(), "other", None);
        assert!(others.starts_with(&first));
        set_mode(&first, 0);
        let worktree = AnchoredDir::find(repo.path()).unwrap().unwrap();
        // Where the file system keeps no creation time, only the number counts.
        let dated = created(&worktree, &first).is_some();
        if dated {
            root.numbers.insert(1, Some(SystemTime::UNIX_EPOCH));
            let (path, _) = root.remove("session").unwrap_err();
            assert!(path.ends_with("2/.gitignore"), "its own still counts");
        }
        set_mode(&second, 0o700);
        if dated {
            root.remove("session").unwrap();
            assert!(!second.exists());
        }
        root.numbers.insert(1, None);
        let (path, _) = root.remove("session").unwrap_err();
        assert!(path.ends_with("1/.gitignore"));
        set_mode(&first, 0o700);
        assert!(others.exists());
    }

    #[test]
    fn a_link_in_the_repo_leads_nowhere() {
        let (repo, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let file = save_in(outside.path(), "session", None);
        let link = repo.path().join(DIR);
        std::os::unix::fs::symlink(outside.path().join(DIR), link).unwrap();
        assert!(try_save(repo.path(), "session", None).is_err());
        let root = AttachmentRoot::new(repo.path()).unwrap();
        root.remove("session").unwrap();
        assert!(file.exists());
    }
}
