//! Files sent with a prompt that the agent cannot take inline. They lie in the Session's worktree,
//! which a sandbox mounts too, until the Session is deleted.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use percent_encoding::{percent_encode, AsciiSet, NON_ALPHANUMERIC};

use super::AnchoredDir;

const DIR: &str = ".aoe-attachments";
/// Claims a numbered directory for a Session.
const MARKER: &str = ".gitignore";

/// Saves `data` in a numbered directory of its own and returns its path from the worktree. Codex
/// does not copy a path that contains an id: it opens the first file of that type it finds.
pub(crate) fn save(
    worktree: &AnchoredDir,
    session_id: &str,
    name: Option<&str>,
    data: &[u8],
) -> Result<PathBuf> {
    let mut number = 1;
    let (dir, mut marker) = loop {
        let dir = Path::new(DIR).join(number.to_string());
        worktree.ensure_dir(&dir)?;
        match worktree.create_new_regular(&dir.join(MARKER))? {
            Some(marker) => break (dir, marker),
            None => number += 1,
        }
    };
    marker.write_all(owned_by(session_id).as_bytes())?;
    let path = dir.join(file_name(name));
    worktree.open_file(&path, true)?.write_all(data)?;
    Ok(path)
}

/// `*` ignores the marker too, so git sees nothing of the directory.
fn owned_by(session_id: &str) -> String {
    format!("# Attached in session {session_id}\n*\n")
}

/// The end of `name`, without what a path or a shell treats specially.
fn file_name(name: Option<&str>) -> String {
    let name: Vec<char> = name
        .unwrap_or_default()
        .chars()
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

/// Removes what the Session saved in `worktree`.
pub(crate) fn remove(worktree: &Path, session_id: &str) -> Result<()> {
    if !worktree.join(DIR).exists() {
        return Ok(());
    }
    let worktree = AnchoredDir::open(&worktree.canonicalize()?)?;
    let files = worktree.child(Path::new(DIR))?;
    let ours = owned_by(session_id);
    for dir in files.read_dir(Path::new(""), usize::MAX)? {
        let dir = Path::new(&dir);
        let marker = files.read_regular(&dir.join(MARKER), ours.len());
        if matches!(marker, Ok(Some(text)) if text == ours.as_bytes()) {
            files.remove_staged_dir(dir)?;
        }
    }
    // Stays while another Session has files there.
    let _ = worktree.remove_empty_dir(Path::new(DIR));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_file_stays_out_of_git() {
        let repo = tempfile::tempdir().unwrap();
        let git = git2::Repository::init(repo.path()).unwrap();
        let worktree = AnchoredDir::open(repo.path()).unwrap();
        for (name, expected) in [
            (Some("../../Q3 (final).xlsx"), "1/Q3--final-.xlsx"),
            (Some(MARKER), "2/gitignore"),
            (None, "3/file"),
        ] {
            let path = save(&worktree, "session", name, b"cells").unwrap();
            assert_eq!(path, Path::new(DIR).join(expected));
            assert_eq!(std::fs::read(repo.path().join(path)).unwrap(), b"cells");
        }
        let mut untracked = git2::StatusOptions::new();
        untracked.include_untracked(true);
        assert!(git.statuses(Some(&mut untracked)).unwrap().is_empty());
    }

    #[test]
    fn a_link_in_the_repo_leads_nowhere() {
        let (repo, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let theirs = AnchoredDir::open(outside.path()).unwrap();
        save(&theirs, "session", None, b"x").unwrap();
        let link = repo.path().join(DIR);
        std::os::unix::fs::symlink(outside.path().join(DIR), link).unwrap();
        let worktree = AnchoredDir::open(repo.path()).unwrap();
        assert!(save(&worktree, "session", None, b"x").is_err());
        assert!(remove(repo.path(), "session").is_err());
        assert!(outside.path().join(DIR).join("1/file").exists());
    }
}
