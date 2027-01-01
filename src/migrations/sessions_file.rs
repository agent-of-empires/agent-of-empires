//! Shared `sessions.json` enumeration and row healing for migrations.

use crate::session::serde_helpers::parse_unique;
use crate::session::{AnchoredDir, DirectoryIdentity, ResolvedDataFile};
use anyhow::{Context, Result};
use serde_json::{value::RawValue, Map, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

/// Every profile's `sessions.json`, then the legacy top-level one from the
/// pre-profiles layout.
pub(super) fn session_files(app_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let profiles = app_dir.join("profiles");
    if profiles.try_exists()? {
        for entry in fs::read_dir(&profiles)? {
            let path = entry?.path();
            match fs::metadata(&path) {
                Ok(metadata) if metadata.is_dir() => paths.push(path.join("sessions.json")),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", path.display()))
                }
            }
        }
    }
    paths.push(app_dir.join("sessions.json"));
    Ok(paths)
}

/// Lock and back up beside the profile's link, as Storage does. Resolve its data target once.
pub(super) struct PinnedSessions {
    directory: AnchoredDir,
    pub file: ResolvedDataFile,
}

/// What a session file's path led to. Identities, not open handles: an install can have more
/// profiles than a process may have open files.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SessionsTarget {
    profile: DirectoryIdentity,
    directory: DirectoryIdentity,
    name: OsString,
}

impl PinnedSessions {
    fn resolve(path: &Path) -> Result<Option<Self>> {
        // Missing files, including dangling links, have no sessions to migrate.
        if !path.try_exists()? {
            return Ok(None);
        }
        let directory =
            AnchoredDir::open_reference(path.parent().context("missing profile directory")?)?;
        let file =
            directory.resolve_file(path.file_name().context("missing session file name")?)?;
        Ok(Some(Self { directory, file }))
    }

    /// Returns what `path` led to, for [`MigratedSessions::verify_current`].
    pub(super) fn migrate(
        path: &Path,
        apply: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<Option<SessionsTarget>> {
        let Some(pinned) = Self::resolve(path)? else {
            return Ok(None);
        };
        let (lock, lock_path) = pinned
            .directory
            .open_lock(crate::session::STORAGE_LOCK_FILENAME.as_ref())?;
        let _lock = crate::session::acquire_open_storage_flock(lock, &lock_path)?;
        apply(&pinned)?;
        Ok(Some(pinned.target()?))
    }

    pub(super) fn backup(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        crate::session::backup_pinned_before_migration(
            &self.directory,
            path.file_name().context("missing session file name")?,
            bytes,
        )
    }

    fn target(&self) -> Result<SessionsTarget> {
        let (directory, name) = self.file.target()?;
        Ok(SessionsTarget {
            profile: self.directory.directory_identity()?,
            directory,
            name: name.to_owned(),
        })
    }
}

/// Every session file a migration went through, with what each path led to then.
pub(super) struct MigratedSessions<'a> {
    app_dir: &'a Path,
    files: BTreeMap<PathBuf, Option<SessionsTarget>>,
}

impl<'a> MigratedSessions<'a> {
    pub(super) fn run(
        app_dir: &'a Path,
        migrate: impl Fn(&Path) -> Result<Option<SessionsTarget>>,
    ) -> Result<Self> {
        let mut files = BTreeMap::new();
        for path in session_files(app_dir)? {
            let target = migrate(&path)?;
            files.insert(path, target);
        }
        Ok(Self { app_dir, files })
    }

    /// Reopen only the bindings checked in the first pass, without holding locks across SQLite.
    pub(super) fn revisit(
        &self,
        apply: impl Fn(&Path, &PinnedSessions) -> Result<()>,
    ) -> Result<()> {
        self.verify_current()?;
        for (path, expected) in &self.files {
            let target = PinnedSessions::migrate(path, |pinned| {
                anyhow::ensure!(
                    Some(&pinned.target()?) == expected.as_ref(),
                    "{} changed profiles during the upgrade. Start AoE again to finish.",
                    path.display()
                );
                apply(path, pinned)
            })?;
            anyhow::ensure!(
                &target == expected,
                "{} changed during the upgrade. Start AoE again to finish.",
                path.display()
            );
        }
        Ok(())
    }

    /// Call after the migration's last lock wait: an account switcher can relink a profile during
    /// any of them, and the schema must not count a target that was never migrated.
    pub(super) fn verify_current(&self) -> Result<()> {
        for path in session_files(self.app_dir)?.iter().chain(self.files.keys()) {
            let now = PinnedSessions::resolve(path)?
                .map(|pinned| pinned.target())
                .transpose()?;
            anyhow::ensure!(
                self.files.get(path).and_then(Option::as_ref) == now.as_ref(),
                "{} changed profiles during the upgrade. Start AoE again to finish.",
                path.display()
            );
        }
        Ok(())
    }
}

/// A row of a session list. One that repeats a field keeps its exact text, since nothing says
/// which value was meant.
#[derive(serde::Serialize)]
#[serde(untagged)]
pub(super) enum Row {
    Parsed(Value),
    Ambiguous(Box<RawValue>),
}

impl Row {
    pub(super) fn value(&self) -> Option<&Value> {
        match self {
            Self::Parsed(value) => Some(value),
            Self::Ambiguous(_) => None,
        }
    }

    pub(super) fn value_mut(&mut self) -> Option<&mut Value> {
        match self {
            Self::Parsed(value) => Some(value),
            Self::Ambiguous(_) => None,
        }
    }
}

/// Read every occurrence, including escaped spellings, without choosing a value for repeated keys.
pub(super) fn raw_fields<'a>(
    object: &'a RawValue,
    name: &str,
) -> serde_json::Result<Vec<&'a RawValue>> {
    use serde::de::{MapAccess, Visitor};
    use serde::Deserializer;

    struct Fields<'a>(&'a str);
    impl<'de> Visitor<'de> for Fields<'_> {
        type Value = Vec<&'de RawValue>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut fields = Vec::new();
            while let Some(key) = map.next_key::<&RawValue>()? {
                let value = map.next_value::<&RawValue>()?;
                // An invalid escape cannot match, but a later field can still carry a handoff.
                if serde_json::from_str::<String>(key.get()).is_ok_and(|name| name == self.0) {
                    fields.push(value);
                }
            }
            Ok(fields)
        }
    }
    if !object.get().starts_with('{') {
        return Ok(Vec::new());
    }
    serde_json::Deserializer::from_str(object.get()).deserialize_map(Fields(name))
}

/// Parse a session list row by row, so an ambiguous one does not hold back its neighbors.
pub(super) fn parse_rows(bytes: &[u8]) -> serde_json::Result<Vec<Row>> {
    let rows: Vec<Box<RawValue>> = serde_json::from_slice(bytes)?;
    Ok(rows
        .into_iter()
        .map(|row| match parse_unique(row.get().as_bytes()) {
            Ok(value) => Row::Parsed(value),
            Err(_) => Row::Ambiguous(row),
        })
        .collect())
}

/// Whether `rows` has ambiguous ones, warning that they are kept for repair.
pub(super) fn warn_ambiguous(path: &Path, migration: &str, rows: &[Row]) -> bool {
    let errors: Vec<String> = rows
        .iter()
        .filter_map(|row| match row {
            Row::Ambiguous(row) => parse_unique(row.get().as_bytes()).err(),
            Row::Parsed(_) => None,
        })
        .map(|error| error.to_string())
        .collect();
    if !errors.is_empty() {
        warn!(target: "migrations", migration, path = %path.display(), ?errors, "Preserved session rows that cannot be read safely; repair them and run aoe migrate");
    }
    !errors.is_empty()
}

/// A `sessions.json` as a migration that must not lose its rows sees it.
pub(super) enum SessionList {
    Rows {
        content: String,
        rows: Vec<Value>,
        /// Other rows were too ambiguous to read, and still owe the migration once repaired.
        ambiguous: bool,
    },
    Missing,
    /// Left untouched for the migration's recovery under `aoe migrate`.
    Unreadable,
}

/// Read `path` for `migration`, warning when it is kept for repair. A blank file is
/// missing.
pub(super) fn read_rows(path: &Path, migration: &str) -> SessionList {
    let content = match fs::read_to_string(path) {
        Ok(content) if content.trim().is_empty() => return SessionList::Missing,
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return SessionList::Missing,
        Err(error) => {
            warn!(target: "migrations", migration, path = %path.display(), %error, "Preserved unreadable session list; repair it and run aoe migrate");
            return SessionList::Unreadable;
        }
    };
    match parse_rows(content.as_bytes()) {
        Ok(rows) => SessionList::Rows {
            ambiguous: warn_ambiguous(path, migration, &rows),
            rows: rows
                .into_iter()
                .filter_map(|row| match row {
                    Row::Parsed(value) => Some(value),
                    Row::Ambiguous(_) => None,
                })
                .collect(),
            content,
        },
        Err(error) => {
            warn!(target: "migrations", migration, path = %path.display(), %error, "Preserved a session list that does not parse; repair it and run aoe migrate");
            SessionList::Unreadable
        }
    }
}

/// Apply `heal` to every unambiguous row of a `sessions.json` document, writing the file
/// back when any row reports a change, and answering how many did. A document
/// that does not parse is skipped: these heals are best-effort and an
/// unreadable file must not abort boot or spam every launch.
pub(super) fn heal_rows(
    path: &Path,
    content: &str,
    mut heal: impl FnMut(&mut Map<String, Value>) -> bool,
) -> Result<usize> {
    let mut rows = match parse_rows(content.as_bytes()) {
        Ok(rows) => rows,
        Err(e) => {
            debug!("failed to parse {}: {e}, skipping", path.display());
            return Ok(0);
        }
    };
    let mut healed = 0usize;
    for row in rows.iter_mut().filter_map(Row::value_mut) {
        if let Some(row) = row.as_object_mut() {
            if heal(row) {
                healed += 1;
            }
        }
    }
    if healed > 0 {
        crate::session::atomic_write(path, serde_json::to_string_pretty(&rows)?.as_bytes())?;
    }
    Ok(healed)
}

/// Whether a row is archived, i.e. carries a non-null `archived_at`.
pub(super) fn is_archived(row: &Map<String, Value>) -> bool {
    row.get("archived_at").is_some_and(|v| !v.is_null())
}

/// A row's persisted `status`.
pub(super) fn status(row: &Map<String, Value>) -> Option<&str> {
    row.get("status").and_then(|v| v.as_str())
}

/// Put a row back at `idle`.
pub(super) fn settle_to_idle(row: &mut Map<String, Value>) {
    row.insert("status".to_string(), Value::String("idle".to_string()));
}
