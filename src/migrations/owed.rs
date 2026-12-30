//! The files a migration skipped and still owes: one per line, relative to the app directory.

use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::path::Path;

/// Whether a migration runs over every file, or retries what it owes under `aoe migrate`.
#[derive(Clone, Copy)]
pub(super) enum Pass {
    Upgrade,
    Recovery,
}

/// How `path` is listed.
pub(super) fn name(app_dir: &Path, path: &Path) -> String {
    path.strip_prefix(app_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// The list at `pending`, or `None` when there is none.
pub(super) fn read(pending: &Path) -> Result<Option<BTreeSet<String>>> {
    match std::fs::read_to_string(pending) {
        Ok(owed) => Ok(Some(owed.lines().map(str::to_owned).collect())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to read {}", pending.display())),
    }
}

pub(super) fn write(pending: &Path, owed: BTreeSet<String>) -> Result<()> {
    if owed.is_empty() {
        return Ok(std::fs::remove_file(pending)?);
    }
    let lines = owed.into_iter().collect::<Vec<_>>().join("\n");
    crate::session::atomic_write(pending, lines.as_bytes())
}

/// Let what `old`'s files owe be found under `new` too, before its directory moves there.
pub(super) fn profile_renaming(pending: &Path, old: &str, new: &str) -> Result<()> {
    edit(pending, |owed| {
        let old = format!("profiles/{old}/");
        let renamed: Vec<_> = owed
            .iter()
            .filter_map(|file| Some(format!("profiles/{new}/{}", file.strip_prefix(&old)?)))
            .collect();
        owed.extend(renamed);
    })
}

/// Forget what the files of a profile that is gone owe, so a later one of that name does not.
pub(super) fn profile_gone(pending: &Path, name: &str) -> Result<()> {
    let files = format!("profiles/{name}/");
    edit(pending, |owed| {
        owed.retain(|file| !file.starts_with(&files))
    })
}

fn edit(pending: &Path, change: impl FnOnce(&mut BTreeSet<String>)) -> Result<()> {
    let Some(before) = read(pending)? else {
        return Ok(());
    };
    let mut owed = before.clone();
    change(&mut owed);
    if owed == before {
        return Ok(());
    }
    write(pending, owed)
}
