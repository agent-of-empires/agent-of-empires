//! Files sent with a prompt that the agent cannot take inline. They lie in the Session's worktree,
//! which a sandbox mounts too, until the Session is deleted.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use percent_encoding::{percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use super::AnchoredDir;
use crate::acp::event_store::AttachmentBlob;
use crate::git::GitWorktree;

pub(crate) const DIR: &str = ".aoe-attachments";
pub const NOT_SAVED: &str =
    "The attached files could not be saved in the project folder, where the agent reads them. \
     Check its free space and permissions, and in a Sandbox its volumes. The daemon log has the \
     cause.";
/// Names the Session and the file that a numbered directory was made for.
const MARKER: &str = ".gitignore";

/// The files of one prompt, deleted again unless they are kept.
pub struct SavedFiles {
    worktree: AnchoredDir,
    agent_root: PathBuf,
    /// Relative to the worktree, by attachment id.
    paths: HashMap<String, PathBuf>,
}

impl SavedFiles {
    /// Where each file is, for the host and for the agent.
    pub fn places(&self) -> impl Iterator<Item = (PathBuf, PathBuf)> + '_ {
        let paths = self.paths.values();
        paths.map(|path| (self.worktree.path().join(path), self.agent_root.join(path)))
    }

    /// Keeps the files until the Session is deleted. Returns where the agent finds each, by
    /// attachment id.
    pub fn keep(mut self) -> HashMap<String, PathBuf> {
        let paths = std::mem::take(&mut self.paths).into_iter();
        paths
            .map(|(id, path)| (id, self.agent_root.join(path)))
            .collect()
    }
}

impl Drop for SavedFiles {
    fn drop(&mut self) {
        for path in self.paths.values() {
            let _ = discard(&self.worktree, path);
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
}

/// What failed, with the path that it is about.
type Failure = (PathBuf, anyhow::Error);

impl AttachmentRoot {
    /// Fails where a file could not be deleted again.
    pub fn new(folder: &Path, session_id: &str) -> Result<Self> {
        Ok(Self::with_admin(folder, session_id)?.0)
    }

    fn with_admin(folder: &Path, session_id: &str) -> Result<(Self, Option<AnchoredDir>)> {
        let folder = folder.canonicalize()?;
        each_file(&folder, session_id, |_, _| Ok(()))?;
        let linked = folder.ancestors().find_map(|dir| {
            let admin = GitWorktree::linked_admin(dir).transpose()?;
            let admin = admin.with_context(|| format!("reading Git's files of {}", dir.display()));
            Some(admin.map(|admin| (dir, admin)))
        });
        let (checkout, admin) = linked.transpose()?.unzip();
        let checkout = checkout.unwrap_or(&folder).to_path_buf();
        let path = folder.strip_prefix(&checkout)?.to_path_buf();
        let root = Self {
            checkout,
            path,
            admin: admin.as_ref().map(|admin| admin.path().to_path_buf()),
        };
        Ok((root, admin))
    }

    /// Removes the files that the Session saved here, and nothing else that was put there.
    pub(crate) fn remove(&self, session_id: &str) -> Result<(), Failure> {
        let clean = |checkout: &Path| {
            let folder = checkout.join(&self.path);
            let removed = each_file(&folder, session_id, discard);
            removed.map(drop).map_err(|error| (folder.join(DIR), error))
        };
        let Some(admin) = &self.admin else {
            return clean(&self.checkout);
        };
        let recorded = marked(admin, session_id).and_then(marked_checkout);
        let old_place = self.checkout.join(&self.path);
        let files_there = || each_file(&old_place, session_id, |_, _| Ok(()));
        let named = match self.named_mark(session_id) {
            // It can be somebody else's now, and no file of the Session is there.
            Err(_) if matches!(files_there(), Ok(false)) => Ok(None),
            named => named.and_then(marked_checkout),
        };
        match (recorded, named) {
            (Ok(Some(checkout)), _) | (_, Ok(Some(checkout))) => clean(&checkout),
            (Err(failure), _) | (_, Err(failure)) => Err(failure),
            // The worktree is gone. What is at its old place now can be a backup.
            _ => Ok(()),
        }
    }

    /// Takes the mark away, once nothing looks for the files any more: several folders can be in
    /// one worktree.
    pub(crate) fn unmark(&self, session_id: &str) -> Result<(), Failure> {
        let Some(admin) = &self.admin else {
            return Ok(());
        };
        let dirs = [marked(admin, session_id), self.named_mark(session_id)];
        for dir in dirs.into_iter().flatten().flatten() {
            let removed = dir.remove_file(&mark_name(session_id));
            removed.map_err(|error| (dir.path().to_path_buf(), error))?;
        }
        Ok(())
    }

    /// The marked directory that the worktree's old place names now. `git worktree repair` changes
    /// it after the repository was moved.
    fn named_mark(&self, session_id: &str) -> Result<Option<AnchoredDir>, Failure> {
        let admin = GitWorktree::admin_dir(&self.checkout);
        match admin.map_err(|error| (self.checkout.clone(), error))? {
            Some(admin) => marked(&admin, session_id),
            None => Ok(None),
        }
    }
}

/// An empty file in a linked worktree's directory in the repository. A copy of the worktree, or
/// the next one that Git gives this directory to, does not have it.
fn mark_name(session_id: &str) -> PathBuf {
    format!("aoe-attached-{session_id}").into()
}

/// Marks a linked worktree in its directory in the repository, so that `remove` knows it again.
fn mark(admin: &AnchoredDir, session_id: &str) -> Result<()> {
    admin.create_new_regular(&mark_name(session_id))?;
    let mark = admin.open_regular(&mark_name(session_id), 0)?;
    anyhow::ensure!(mark.is_some(), "something else has the mark's name");
    Ok(())
}

/// The directory `admin`, if the Session's mark is in it.
fn marked(admin: &Path, session_id: &str) -> Result<Option<AnchoredDir>, Failure> {
    let failure = |error| (admin.to_path_buf(), error);
    let Some(dir) = AnchoredDir::find(admin).map_err(failure)? else {
        return Ok(None);
    };
    let mark = dir.open_regular(&mark_name(session_id), 0);
    Ok(mark.map_err(failure)?.map(|_| dir))
}

/// The linked worktree that a marked directory belongs to.
fn marked_checkout(admin: Option<AnchoredDir>) -> Result<Option<PathBuf>, Failure> {
    let Some(admin) = admin else {
        return Ok(None);
    };
    let git_file = GitWorktree::worktree_git_file(&admin);
    let git_file = git_file.map_err(|error| (admin.path().to_path_buf(), error))?;
    let Some(checkout) = git_file.as_deref().and_then(Path::parent) else {
        return Ok(None);
    };
    let named = GitWorktree::admin_dir(checkout);
    let named = named.map_err(|error| (checkout.to_path_buf(), error))?;
    // Another repository's worktree can be there now, also one that can't be read.
    let named = named.and_then(|named| named.canonicalize().ok());
    Ok((named.as_deref() == Some(admin.path())).then(|| checkout.to_path_buf()))
}

/// Saves each file in a numbered directory of its own: with an id in the path, Codex often opened
/// the first file of that type it found instead. `agent_root` is the worktree's path for the agent.
pub fn save(
    worktree: AnchoredDir,
    agent_root: PathBuf,
    session_id: &str,
    files: &[AttachmentBlob],
) -> Result<SavedFiles> {
    let (_, admin) = AttachmentRoot::with_admin(worktree.path(), session_id)?;
    if let Some(admin) = admin {
        mark(&admin, session_id).context("marking the worktree")?;
    }
    let mut saved = SavedFiles {
        worktree,
        agent_root,
        paths: HashMap::new(),
    };
    for file in files {
        let name = file_name(file.name.as_deref());
        let (path, mut copy) = create(&saved.worktree, session_id, &name)?;
        saved.paths.insert(file.id.clone(), path);
        copy.write_all(&file.data)?;
    }
    Ok(saved)
}

/// Makes the next numbered directory, with the marker and an empty file. A directory that exists
/// is never used, whatever is in it.
fn create(worktree: &AnchoredDir, session_id: &str, name: &str) -> Result<(PathBuf, File)> {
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
        let text = marker_head(session_id) + name + "\n";
        let marked = marker.write_all(text.as_bytes()).map_err(Into::into);
        let path = Path::new(DIR).join(&dir).join(name);
        match marked.and_then(|()| files.create_new_regular(&dir.join(name))) {
            Ok(Some(copy)) => return Ok((path, copy)),
            // Only the marker goes: a file that is there now is not ours.
            other => {
                let _ = discard(worktree, &path.with_file_name(MARKER));
                other?;
            }
        }
    }
}

/// The file's name follows. Git hides only these two, and shows what an agent puts beside them.
fn marker_head(session_id: &str) -> String {
    format!("# Attached in session {session_id}\n/{MARKER}\n/")
}

/// The file that this Session's marker names.
fn marked_file(marker: &[u8], session_id: &str) -> Option<String> {
    let name = std::str::from_utf8(marker)
        .ok()?
        .strip_prefix(&marker_head(session_id))?
        .strip_suffix('\n')?;
    (name == file_name(Some(name))).then(|| name.to_string())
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

/// Calls `each` with every file that the Session saved in `folder`. Returns whether there is one.
fn each_file(
    folder: &Path,
    session_id: &str,
    each: impl Fn(&AnchoredDir, &Path) -> Result<()>,
) -> Result<bool> {
    let mut found = false;
    let Some(worktree) = AnchoredDir::find(folder)? else {
        return Ok(found);
    };
    let is_dir = |path: &Path| worktree.directory_modified(path).map(|time| time.is_some());
    if !is_dir(Path::new(DIR))? {
        return Ok(found);
    }
    for name in worktree.read_dir_complete(Path::new(DIR), usize::MAX)? {
        let dir = Path::new(DIR).join(name);
        if !is_dir(&dir)? {
            continue;
        }
        let marker = worktree.read_regular(&dir.join(MARKER), 1024)?;
        if let Some(name) = marker.and_then(|marker| marked_file(&marker, session_id)) {
            each(&worktree, &dir.join(name))?;
            found = true;
        }
    }
    Ok(found)
}

/// Removes a saved file with its marker. The directories stay while anything else is in them.
fn discard(worktree: &AnchoredDir, path: &Path) -> Result<()> {
    worktree.remove_file(path)?;
    worktree.remove_file(&path.with_file_name(MARKER))?;
    for dir in path.ancestors().skip(1).take(2) {
        let _ = worktree.remove_empty_dir(dir);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn save_in(repo: &Path, session_id: &str, name: Option<&str>) -> SavedFiles {
        let file = AttachmentBlob {
            id: "id".into(),
            kind: crate::daemon::PromptAttachmentKind::Resource,
            mime_type: "application/zip".into(),
            name: name.map(str::to_string),
            data: b"cells".to_vec(),
        };
        let worktree = AnchoredDir::open(repo).unwrap();
        save(worktree, repo.into(), session_id, &[file]).unwrap()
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
            let saved = save_in(repo.path(), "session", name).keep();
            assert_eq!(saved["id"], repo.path().join(DIR).join(expected));
            assert_eq!(std::fs::read(&saved["id"]).unwrap(), b"cells");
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
        drop(save_in(repo.path(), "session", name));
        assert!(!repo.path().join(DIR).exists(), "the prompt was not sent");

        // What an agent put there, also under a number and beside a file it got.
        let files = repo.path().join(DIR);
        std::fs::create_dir_all(files.join("1")).unwrap();
        std::fs::write(files.join("1/a.csv"), "agent").unwrap();
        save_in(repo.path(), "session", name).keep();
        std::fs::write(files.join("2/out.csv"), "agent").unwrap();
        save_in(repo.path(), "other", name).keep();
        save_in(repo.path(), "session", name).keep();

        let root = AttachmentRoot::new(repo.path(), "session").unwrap();
        root.remove("session").unwrap();
        for (path, expected) in [
            ("1/a.csv", Some("agent")),
            ("2/a.csv", None),
            ("2/out.csv", Some("agent")),
            ("3/a.csv", Some("cells")),
        ] {
            let left = std::fs::read_to_string(files.join(path)).ok();
            assert_eq!(left.as_deref(), expected, "{path}");
        }
        assert!(!files.join("4").exists());
    }

    #[test]
    fn the_mark_goes_into_the_directory_that_was_checked() {
        let (repo, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // An agent can make such a directory in its worktree, and swap what is above it.
        let folder = repo.path().join("above");
        std::fs::create_dir_all(folder.join("admin")).unwrap();
        std::fs::write(repo.path().join(".git"), "gitdir: above/admin").unwrap();
        std::fs::write(folder.join("admin/gitdir"), "../../.git").unwrap();
        let (_, admin) = AttachmentRoot::with_admin(repo.path(), "session").unwrap();

        std::fs::rename(&folder, repo.path().join("moved")).unwrap();
        std::fs::create_dir(outside.path().join("admin")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &folder).unwrap();
        mark(&admin.unwrap(), "session").unwrap();
        let marked = |folder: &Path| folder.join("admin").join(mark_name("session")).exists();
        assert!(!marked(outside.path()));
        assert!(marked(&repo.path().join("moved")));
    }

    #[test]
    fn a_link_in_the_repo_leads_nowhere() {
        let (repo, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        save_in(outside.path(), "session", None).keep();
        let link = repo.path().join(DIR);
        std::os::unix::fs::symlink(outside.path().join(DIR), link).unwrap();
        let worktree = AnchoredDir::open(repo.path()).unwrap();
        assert!(create(&worktree, "session", "file").is_err());
        let root = AttachmentRoot::new(repo.path(), "session").unwrap();
        root.remove("session").unwrap();
        assert!(outside.path().join(DIR).join("1/file").exists());
    }
}
