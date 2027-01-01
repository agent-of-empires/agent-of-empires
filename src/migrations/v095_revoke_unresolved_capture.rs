//! Historical unresolved launches retain their owner, but not permission to capture a new launch.

use super::{sessions_file, v094_handoff_native_history};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

pub fn run() -> Result<()> {
    visit_components(&crate::session::get_app_dir()?, Pass::Apply, || {})
}

/// The inventory preflight precedes all writes. Check the same history requirement against
/// each actual locked input as well, so a changed component cannot bypass the preflight.
pub(super) fn run_from_schema94() -> Result<()> {
    visit_components(&crate::session::get_app_dir()?, Pass::ApplySchema94, || {})
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Apply,
    ApplySchema94,
    CapturePreflight,
    RepairPreflight,
    Schema94Preflight,
}

/// Refuse ambiguous capture before any earlier writer can erase it. A schema 94 upgrade
/// also needs positive history evidence before advancing the shared preview/main marker.
pub(super) fn preflight(current: u32) -> Result<()> {
    let pass = match current {
        0..=92 => Pass::CapturePreflight,
        94 => Pass::Schema94Preflight,
        _ => Pass::RepairPreflight,
    };
    visit_components(&crate::session::get_app_dir()?, pass, || {}).with_context(|| {
        if pass.requires_history() {
            "Cannot prove terminal handoff history at schema 94 (main and the capture preview shared this version); refusing to upgrade without original authority"
        } else {
            "Migration preflight failed"
        }
    })
}

impl Pass {
    fn applies(self) -> bool {
        matches!(self, Self::Apply | Self::ApplySchema94)
    }

    fn requires_history(self) -> bool {
        matches!(self, Self::Schema94Preflight | Self::ApplySchema94)
    }

    fn checks_duplicates(self) -> bool {
        self.requires_history() || self == Self::RepairPreflight
    }
}

#[cfg(test)]
fn run_in_before_journal(app: &Path, before_journal: impl FnOnce()) -> Result<()> {
    visit_components(app, Pass::Apply, before_journal)
}

fn visit_components(app: &Path, pass: Pass, before_journal: impl FnOnce()) -> Result<()> {
    let inventory = || sessions_file::session_files_with_inventory(app, pass.requires_history());
    let mut paths = inventory()?;
    paths.sort();
    let mut inspected = Vec::with_capacity(paths.len());
    for path in &paths {
        inspected.push(visit_sessions(path, pass)?);
    }
    before_journal();
    visit_journal(app, pass)?;
    // The journal lock can wait after all profile locks have been released. Keep only
    // lightweight identities, then re-open every binding after that final wait.
    let mut current = inventory()?;
    current.sort();
    ensure!(
        current == paths,
        "Session inventory changed during unresolved capture migration; retry aoe migrate"
    );
    for profile in inspected {
        profile.verify()?;
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct InspectedProfile {
    path: PathBuf,
    directory: Option<crate::session::DirectoryIdentity>,
    target: Option<(crate::session::DirectoryIdentity, std::ffi::OsString)>,
    version: Option<(u64, u64, u64, i64, i64, i64, i64)>,
}

impl InspectedProfile {
    fn missing(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            directory: None,
            target: None,
            version: None,
        }
    }

    fn bound(
        path: &Path,
        directory: &crate::session::AnchoredDir,
        file: &crate::session::ResolvedDataFile,
    ) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let version = match file.open_read_snapshot() {
            Ok(Some((snapshot, _))) => {
                let metadata = snapshot.metadata()?;
                Some((
                    metadata.dev(),
                    metadata.ino(),
                    metadata.len(),
                    metadata.mtime(),
                    metadata.mtime_nsec(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                ))
            }
            // Unreadable legacy components remain retained, not made into empty rows.
            Ok(None) | Err(_) => None,
        };
        Ok(Self {
            path: path.to_owned(),
            directory: Some(directory.directory_identity()?),
            target: Some(file.binding_identity()?),
            version,
        })
    }

    fn verify(&self) -> Result<()> {
        let current = if self.path.try_exists()? {
            let directory = crate::session::AnchoredDir::open_reference(
                self.path.parent().expect("session file has a parent"),
            )?;
            let file =
                directory.resolve_file(self.path.file_name().expect("session file has a leaf"))?;
            Self::bound(&self.path, &directory, &file)?
        } else {
            Self::missing(&self.path)
        };
        ensure!(*self == current,
            "Session component {} changed after inspection; original replacement bytes retained. Repair or retry aoe migrate before startup", self.path.display());
        Ok(())
    }
}

#[cfg(test)]
fn migrate_sessions(path: &Path) -> Result<()> {
    visit_sessions(path, Pass::Apply).map(|_| ())
}

fn visit_sessions(path: &Path, pass: Pass) -> Result<InspectedProfile> {
    if !component_exists(path, pass)? {
        return Ok(InspectedProfile::missing(path));
    }
    let parent = path.parent().expect("session file has a parent");
    let leaf = path.file_name().expect("session file has a leaf");
    let directory = crate::session::AnchoredDir::open_reference(parent)?;
    let file = directory.resolve_file(leaf)?;
    let (lock, lock_path) = directory.open_lock(crate::session::STORAGE_LOCK_FILENAME.as_ref())?;
    let _lock = crate::session::acquire_open_storage_flock(lock, &lock_path)?;
    let verify_binding = || -> Result<()> {
        let current = crate::session::AnchoredDir::open_reference(parent)?;
        ensure!(
            directory.same_directory(&current)?
                && file.same_target(&current.resolve_file(leaf)?)?,
            "session component binding changed"
        );
        Ok(())
    };
    verify_binding()?;
    let result = (|| -> Result<()> {
        let content = match file.read() {
            Ok(Some(content)) => content,
            Ok(None) => {
                ensure!(
                    !pass.requires_history(),
                    "{} disappeared during inspection",
                    path.display()
                );
                return Ok(());
            }
            Err(error) if pass.requires_history() => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
            Err(error) => {
                warn!(target: "migrations.v095", path = %path.display(), %error, "Preserved unreadable session component; repair it and run aoe migrate");
                return Ok(());
            }
        };
        // Preserve malformed unrelated components under the established metadata-repair policy.
        if !content.trim_start().starts_with('[')
            || serde_json::from_str::<serde::de::IgnoredAny>(&content).is_err()
        {
            ensure!(
                !pass.requires_history(),
                "unreadable session list in {}",
                path.display()
            );
            warn!(target: "migrations.v095", path = %path.display(), "Preserved malformed session component; repair it and run aoe migrate");
            return Ok(());
        }
        let mut edits = Vec::new();
        collect_capture_edits(&content, 0..content.len(), Slot::Sessions, &mut edits)
            .with_context(|| format!(
                "Ambiguous unresolved launch capture in {}; original bytes retained. Repair the duplicate or malformed capture evidence, then run aoe migrate", path.display()
            ))?;
        if pass.checks_duplicates() {
            let rows =
                v094_handoff_native_history::read_sessions(content.as_bytes(), path, "v095")?;
            if pass.requires_history() {
                let rows =
                    rows.with_context(|| format!("unreadable session list in {}", path.display()))?;
                for (index, row) in rows.iter().enumerate() {
                    v094_handoff_native_history::require_recorded_history(row)
                        .with_context(|| format!("session row {index} in {}", path.display()))?;
                }
            }
        }
        if pass.applies() && !edits.is_empty() {
            verify_binding()?;
            ensure!(
                file.read()?.as_deref() == Some(content.as_str()),
                "session component changed"
            );
            crate::session::backup_bound_migration_bytes(&directory, leaf, content.as_bytes())?;
            verify_binding()?;
            file.replace_preserving_permissions(&apply_capture_edits(&content, &mut edits))?;
            file.sync_parent()?;
            verify_binding()?;
            info!(target: "migrations.v095", changed = edits.len(), path = %path.display(), "Revoked historical unresolved launch capture");
        }
        Ok(())
    })();
    result?;
    verify_binding()?;
    let inspected = InspectedProfile::bound(path, &directory, &file)?;
    verify_binding()?;
    Ok(inspected)
}

fn component_exists(path: &Path, pass: Pass) -> Result<bool> {
    if path.try_exists()? {
        return Ok(true);
    }
    if pass.requires_history() {
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => anyhow::bail!("unreadable data file reference {}", path.display()),
        }
    }
    Ok(false)
}

#[cfg(test)]
fn migrate_journal(app: &Path) -> Result<()> {
    visit_journal(app, Pass::Apply)
}

fn visit_journal(app: &Path, pass: Pass) -> Result<()> {
    let path = app.join(crate::session::purge_owners::FILE_NAME);
    if !component_exists(&path, pass)? {
        return Ok(());
    }
    let root = crate::session::AnchoredDir::open(app)?;
    let file = root.bind_file(crate::session::purge_owners::FILE_NAME.as_ref())?;
    let (lock, lock_path) = file.open_sidecar()?;
    let _guard = crate::session::acquire_open_storage_flock(lock, &lock_path)?;
    let raw = match file.read() {
        Ok(Some(raw)) => raw,
        Ok(None) => {
            ensure!(
                !pass.requires_history(),
                "{} disappeared during inspection",
                path.display()
            );
            return Ok(());
        }
        Err(error) if pass.requires_history() => {
            return Err(error).with_context(|| format!("reading {}", path.display()));
        }
        Err(error) => {
            warn!(target: "migrations.v095", path = %path.display(), %error, "Preserved unreadable purge journal; repair it and run aoe migrate");
            return Ok(());
        }
    };
    if let Err(error) = serde_json::from_str::<serde::de::IgnoredAny>(&raw) {
        ensure!(
            !pass.requires_history(),
            "unreadable purge journal in {}: {error}",
            path.display()
        );
        warn!(target: "migrations.v095", path = %path.display(), %error, "Preserved malformed purge journal; repair it and run aoe migrate");
        return Ok(());
    }
    let mut edits = Vec::new();
    collect_capture_edits(&raw, 0..raw.len(), Slot::Journal, &mut edits)
        .with_context(|| format!(
            "Ambiguous unresolved launch capture in {}; original bytes retained. Repair the duplicate or malformed capture evidence, then run aoe migrate", path.display()
        ))?;
    if pass.checks_duplicates() {
        let journal = v094_handoff_native_history::read_journal(&raw, &path)?;
        if pass.requires_history() {
            let journal = journal
                .with_context(|| format!("unreadable purge journal in {}", path.display()))?;
            require_journal_history(&journal, &raw, &path)?;
        }
    }
    if !pass.applies() {
        return Ok(());
    }
    // Validate original cleanup authority, but never serialize the typed/upcast result.
    // In particular, owners with missing/null requests remain valid and unchanged.
    if !pass.requires_history() {
        if let Err(error) = crate::session::purge_owners::upcast_journal(
            &raw,
            crate::session::purge_owners::JournalInput::Migration,
        ) {
            warn!(target: "migrations.v095", path = %path.display(), %error, "Preserved malformed purge journal; repair it and run aoe migrate");
            return Ok(());
        }
    }
    if !edits.is_empty() {
        let verify_binding = || -> Result<()> {
            let current = crate::session::AnchoredDir::open(app)?;
            ensure!(
                root.same_directory(&current)?
                    && file.same_target(
                        &current.bind_file(crate::session::purge_owners::FILE_NAME.as_ref())?
                    )?,
                "purge journal binding changed"
            );
            Ok(())
        };
        verify_binding()?;
        ensure!(
            file.read()?.as_deref() == Some(raw.as_str()),
            "purge journal changed"
        );
        crate::session::backup_bound_migration_bytes(
            &root,
            crate::session::purge_owners::FILE_NAME.as_ref(),
            raw.as_bytes(),
        )?;
        verify_binding()?;
        file.replace(&apply_capture_edits(&raw, &mut edits))?;
        file.sync_parent()?;
        verify_binding()?;
        info!(target: "migrations.v095", changed = edits.len(), path = %path.display(), "Revoked historical unresolved launch capture in purge journal");
    }
    Ok(())
}

fn require_journal_history(journal: &Value, raw: &str, path: &Path) -> Result<()> {
    ensure!(
        journal.get("version").and_then(Value::as_u64) == Some(3),
        "unsupported pending purge journal version in {}",
        path.display()
    );
    // Prove the whole envelope is valid before treating a missing request as no handoff.
    crate::session::purge_owners::upcast_journal(
        raw,
        crate::session::purge_owners::JournalInput::Migration,
    )
    .with_context(|| format!("invalid purge authority in {}", path.display()))?;
    let owners = journal["owners"]
        .as_array()
        .context("invalid pending purge journal owners")?;
    for (index, owner) in owners.iter().enumerate() {
        let check = || -> Result<()> {
            let owner = owner.as_object().context("purge owner is not an object")?;
            if let Some(request) = owner.get("request").filter(|request| !request.is_null()) {
                let row = request
                    .get("instance")
                    .context("unreadable purge request instance")?;
                v094_handoff_native_history::require_recorded_history(row)?;
            }
            Ok(())
        };
        check().with_context(|| format!("pending purge owner {index} in {}", path.display()))?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Sessions,
    Instance,
    Conversation,
    PriorTools,
    Birth,
    Handoff,
    Unresolved,
    Journal,
    Owners,
    Owner,
    Request,
}

impl Slot {
    fn child(self, key: &str) -> Option<Self> {
        match (self, key) {
            (Self::Instance | Self::Conversation, "unresolved_launch") => Some(Self::Unresolved),
            (Self::Instance, "prior_tool_session_ids") => Some(Self::PriorTools),
            (Self::Instance, "native_birth_checkpoint") => Some(Self::Birth),
            (Self::Instance, "terminal_handoff") => Some(Self::Handoff),
            (Self::PriorTools, _) => Some(Self::Conversation),
            (Self::Birth, "prior" | "launched") => Some(Self::Conversation),
            (Self::Handoff, "source_conversation" | "terminal") => Some(Self::Conversation),
            (Self::Handoff, "launch") => Some(Self::Birth),
            (Self::Journal, "owners") => Some(Self::Owners),
            (Self::Owner, "request") => Some(Self::Request),
            (Self::Request, "instance") => Some(Self::Instance),
            _ => None,
        }
    }
}

// serde_json::Value collapses duplicate keys. Inspect the original lexical members and
// insert only the missing bits: opaque metadata and damaged unrelated rows stay byte-exact.
// The whole document has already passed serde_json's syntax validation.
fn collect_capture_edits(
    raw: &str,
    span: std::ops::Range<usize>,
    slot: Slot,
    edits: &mut Vec<usize>,
) -> Result<bool> {
    let text = raw[span.clone()].trim();
    if text == "null" {
        return Ok(false);
    }
    if matches!(slot, Slot::Sessions | Slot::Owners) {
        if !text.starts_with('[') {
            return Ok(false);
        }
        let mut ids = std::collections::HashMap::<String, bool>::new();
        let mut has_capture = false;
        for (_, child) in raw_members(raw, span, false)? {
            let row_capture = collect_capture_edits(
                raw,
                child.clone(),
                if slot == Slot::Sessions {
                    Slot::Instance
                } else {
                    Slot::Owner
                },
                edits,
            )?;
            has_capture |= row_capture;
            if slot == Slot::Sessions {
                let mut candidates = HashSet::new();
                if raw[child.clone()].trim_start().starts_with('{') {
                    for (_, value) in raw_members(raw, child, true)?
                        .into_iter()
                        .filter(|(key, _)| key.as_deref() == Some("id"))
                    {
                        if let Ok(id) = serde_json::from_str::<String>(&raw[value]) {
                            candidates.insert(id);
                        }
                    }
                }
                ensure!(
                    !row_capture || !candidates.is_empty(),
                    "unresolved launch capture has no session identity"
                );
                // An unrelated duplicate-id row remains byte-exact, but every candidate
                // spelling participates in collision detection with capture-bearing rows.
                for id in candidates {
                    if let Some(prior_capture) = ids.insert(id, row_capture) {
                        ensure!(
                            !prior_capture && !row_capture,
                            "duplicate session identity carries unresolved launch capture"
                        );
                    }
                }
            }
        }
        return Ok(has_capture);
    }
    if slot == Slot::Unresolved {
        ensure!(
            text.starts_with('{'),
            "unresolved launch authority must use an object, not a sequence or scalar"
        );
    }
    if !text.starts_with('{') {
        // Malformed unrelated rows/snapshot envelopes already fail normal typed decoding.
        return Ok(false);
    }
    let members = raw_members(raw, span.clone(), true)?;
    if slot == Slot::Unresolved {
        let mut keys = HashSet::new();
        for (key, _) in &members {
            let key = key.as_deref().expect("object member has a key");
            if matches!(key, "launch_id" | "plugin" | "capture_current") {
                ensure!(
                    keys.insert(key),
                    "duplicate unresolved launch authority field {key}"
                );
            }
        }
        let launch: Value = serde_json::from_str(text)?;
        if let Some(current) = launch.get("capture_current") {
            ensure!(
                current.is_boolean(),
                "unresolved launch capture_current is not a boolean"
            );
        } else if launch.get("launch_id").is_some_and(Value::is_string)
            && launch.get("plugin").is_some_and(Value::is_string)
        {
            // Valid legacy records are nonempty objects, so the inserted field needs a comma.
            let end = span.start + raw[span.clone()].trim_end().len();
            edits.push(end - 1);
        }
        return Ok(true);
    }
    let mut seen = std::collections::HashMap::<&str, bool>::new();
    let mut has_capture = false;
    let mut identity_keys = 0;
    for (key, child) in &members {
        let key = key.as_deref().expect("object member has a key");
        if slot == Slot::Instance && key == "id" {
            identity_keys += 1;
        }
        let Some(next) = slot.child(key) else {
            continue;
        };
        let child_capture = collect_capture_edits(raw, child.clone(), next, edits)?;
        has_capture |= child_capture;
        if let Some(prior_capture) = seen.insert(key, child_capture) {
            ensure!(
                !prior_capture && !child_capture,
                "duplicate capture snapshot field {key}"
            );
        }
    }
    ensure!(
        slot != Slot::Instance || !has_capture || identity_keys == 1,
        "unresolved launch snapshot has ambiguous session identity"
    );
    Ok(has_capture)
}

// Read one already syntax-checked JSON value without materializing its contents.
fn raw_value_end(raw: &str, start: usize) -> Result<usize> {
    let mut stream =
        serde_json::Deserializer::from_str(&raw[start..]).into_iter::<serde::de::IgnoredAny>();
    stream.next().context("missing JSON value")??;
    Ok(start + stream.byte_offset())
}

fn raw_members(
    raw: &str,
    span: std::ops::Range<usize>,
    object: bool,
) -> Result<Vec<(Option<String>, std::ops::Range<usize>)>> {
    let skip = |cursor: &mut usize| {
        while raw
            .as_bytes()
            .get(*cursor)
            .is_some_and(u8::is_ascii_whitespace)
        {
            *cursor += 1;
        }
    };
    let mut cursor = span.start;
    skip(&mut cursor);
    cursor += 1;
    let close = if object { b'}' } else { b']' };
    let mut members = Vec::new();
    loop {
        skip(&mut cursor);
        if raw.as_bytes()[cursor] == close {
            break;
        }
        let key = if object {
            let end = raw_value_end(raw, cursor)?;
            let key = serde_json::from_str::<String>(&raw[cursor..end])?;
            cursor = end;
            skip(&mut cursor);
            ensure!(raw.as_bytes()[cursor] == b':', "missing object colon");
            cursor += 1;
            skip(&mut cursor);
            Some(key)
        } else {
            None
        };
        let end = raw_value_end(raw, cursor)?;
        members.push((key, cursor..end));
        cursor = end;
        skip(&mut cursor);
        if raw.as_bytes()[cursor] == close {
            break;
        }
        ensure!(raw.as_bytes()[cursor] == b',', "missing JSON separator");
        cursor += 1;
    }
    Ok(members)
}

fn apply_capture_edits(raw: &str, edits: &mut [usize]) -> Vec<u8> {
    const FIELD: &str = ",\"capture_current\":false";
    edits.sort_unstable();
    let mut output = Vec::with_capacity(raw.len() + edits.len() * FIELD.len());
    let mut start = 0;
    for &offset in edits.iter() {
        output.extend_from_slice(&raw.as_bytes()[start..offset]);
        output.extend_from_slice(FIELD.as_bytes());
        start = offset;
    }
    output.extend_from_slice(&raw.as_bytes()[start..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn old_instance() -> Value {
        // Use valid snapshot envelopes, but handcraft the schema-93 launch evidence.
        let mut instance = crate::session::persisted_instance_sample();
        instance["id"] = json!("0123456789abcdef");
        instance["lifecycle_generation"] = json!(7);
        // The shape sample populates both mutually exclusive runner and unborn fields.
        instance["terminal_handoff"]["unborn_fence"] = Value::Null;
        instance["opaque"] = json!([7, "kept"]);
        instance["meta"] =
            json!({"unresolved_launch": {"launch_id": "opaque", "plugin": "opaque"}});
        for pointer in [
            "/unresolved_launch",
            "/prior_tool_session_ids/claude/unresolved_launch",
            "/native_birth_checkpoint/prior/unresolved_launch",
            "/native_birth_checkpoint/launched/unresolved_launch",
            "/terminal_handoff/source_conversation/unresolved_launch",
            "/terminal_handoff/terminal/unresolved_launch",
            "/terminal_handoff/launch/prior/unresolved_launch",
            "/terminal_handoff/launch/launched/unresolved_launch",
        ] {
            *instance.pointer_mut(pointer).unwrap() =
                json!({"launch_id": "launch", "plugin": "owner"});
        }
        instance
    }

    fn assert_only_revoked(mut after: Value, before: &Value) {
        fn strip(value: &mut Value, count: &mut usize) {
            match value {
                Value::Object(object) => {
                    if let Some(gate) = object.remove("capture_current") {
                        assert_eq!(gate, false);
                        *count += 1;
                    }
                    for value in object.values_mut() {
                        strip(value, count);
                    }
                }
                Value::Array(values) => {
                    for value in values {
                        strip(value, count);
                    }
                }
                _ => {}
            }
        }
        let mut count = 0;
        strip(&mut after, &mut count);
        assert_eq!(count, 8);
        assert_eq!(&after, before);
    }

    fn frozen_owner(instance: &Value) -> Value {
        json!({
            "token": "67e55044-10b1-426f-9247-bb680e5fe0c8",
            "session_id": instance["id"], "profile": "work",
            "generation": instance["lifecycle_generation"],
            "request": {
                "session_id": instance["id"], "instance": instance,
                "delete_worktree": false, "delete_branch": false, "delete_sandbox": false,
                "force_delete": false, "detach_hooks": false, "keep_scratch": false
            },
            "protection": {"paths": [], "branches": []},
            "runner": {"state": "unresolved", "error": "kept"}
        })
    }

    #[test]
    #[serial_test::serial]
    fn schema93_upgrade_revokes_all_profiles_and_frozen_owner_snapshots() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        let mut old = old_instance();
        old["terminal_handoff"]
            .as_object_mut()
            .unwrap()
            .remove("preserve_native_history");
        let paths = [
            app.join("sessions.json"),
            app.join("profiles/default/sessions.json"),
            app.join("profiles/work/sessions.json"),
        ];
        for path in &paths {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, serde_json::to_vec(&json!([old]))?)?;
        }
        let journal_path = app.join(crate::session::purge_owners::FILE_NAME);
        let owner = frozen_owner(&old);
        let mut absent_request = owner.clone();
        absent_request.as_object_mut().unwrap().remove("request");
        absent_request["token"] = json!("67e55044-10b1-426f-9247-bb680e5fe0c9");
        let mut null_request = absent_request.clone();
        null_request["token"] = json!("67e55044-10b1-426f-9247-bb680e5fe0ca");
        null_request["request"] = Value::Null;
        let journal = json!({"version": 3, "owners": [owner, absent_request, null_request]});
        fs::write(&journal_path, serde_json::to_vec(&journal)?)?;
        super::super::set_version(93)?;
        super::super::run_migrations()?;
        assert_eq!(super::super::get_current_version(), 95);
        let mut expected = old.clone();
        expected["terminal_handoff"]["preserve_native_history"] = json!(false);
        for path in &paths {
            let rows: Value = serde_json::from_slice(&fs::read(path)?)?;
            assert_only_revoked(rows[0].clone(), &expected);
            // Reload the actual persisted gate through the runtime type, not a JSON-only assertion.
            let launch: crate::session::UnresolvedLaunch =
                serde_json::from_value(rows[0]["unresolved_launch"].clone())?;
            assert!(!launch.capture_current);
            assert_eq!(launch.launch_id, "launch");
            assert_eq!(launch.plugin, "owner");
        }
        let mut after: Value = serde_json::from_slice(&fs::read(&journal_path)?)?;
        assert_only_revoked(after["owners"][0]["request"]["instance"].clone(), &expected);
        after["owners"][0]["request"]["instance"] = old;
        assert_eq!(after, journal);
        let originals: Vec<_> = paths
            .iter()
            .chain([&journal_path])
            .map(fs::read)
            .collect::<std::io::Result<_>>()?;
        run()?;
        for (path, bytes) in paths.iter().chain([&journal_path]).zip(originals) {
            assert_eq!(fs::read(path)?, bytes);
        }
        // A decodable snapshot must not let us rewrite malformed cleanup authority.
        for (pointer, invalid) in [
            ("/owners/0/token", json!("not-a-token")),
            ("/owners/0/generation", json!(8)),
            ("/owners/0/protection/branches", json!([[99, "branch"]])),
            ("/owners/0/runner", json!({"state": "unknown"})),
        ] {
            let mut damaged = journal.clone();
            *damaged.pointer_mut(pointer).unwrap() = invalid;
            let bytes = serde_json::to_vec(&damaged)?;
            fs::write(&journal_path, &bytes)?;
            migrate_journal(&app)?;
            assert_eq!(fs::read(&journal_path)?, bytes);
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn schema94_proven_main_and_preview_rows_upgrade_without_guessing_history() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        let sessions = app.join("sessions.json");
        let journal = app.join(crate::session::purge_owners::FILE_NAME);
        let mut main = old_instance();
        main["acp_session_id"] = json!("same");
        main["resume_probe_failed_sid"] = json!("same");
        main["terminal_handoff"]["outcome"] = json!("fresh");
        // Unlike a real main row, the shape fixture includes capture metadata; strip the known
        // slots from this row to exercise the normal main94 path.
        main.as_object_mut().unwrap().remove("unresolved_launch");
        for conversation in [
            "/prior_tool_session_ids/claude",
            "/native_birth_checkpoint/prior",
            "/native_birth_checkpoint/launched",
            "/terminal_handoff/source_conversation",
            "/terminal_handoff/terminal",
            "/terminal_handoff/launch/prior",
            "/terminal_handoff/launch/launched",
        ] {
            main.pointer_mut(conversation)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("unresolved_launch");
        }
        let mut frozen = main.clone();
        frozen["terminal_handoff"]["preserve_native_history"] = json!(true);
        let journal_bytes =
            serde_json::to_vec_pretty(&json!({"version": 3, "owners": [frozen_owner(&frozen)]}))?;
        fs::write(&journal, &journal_bytes)?;
        let plain = json!({"id":"plain"});
        let preview = json!({
            "id":"preview", "terminal_handoff": null,
            "unresolved_launch":{"launch_id":"live", "plugin":"owner", "capture_current": true},
        });
        let legacy =
            json!({"id":"legacy", "unresolved_launch":{"launch_id":"old", "plugin":"owner"}});
        fs::write(
            &sessions,
            serde_json::to_vec_pretty(&json!([main, plain, preview, legacy]))?,
        )?;
        super::super::set_version(94)?;

        super::super::run_migrations()?;

        let rows: Vec<Value> = serde_json::from_slice(&fs::read(&sessions)?)?;
        assert_eq!(&rows[..3], &[main, plain, preview]);
        assert_eq!(rows[3]["unresolved_launch"]["capture_current"], false);
        assert_eq!(fs::read(&journal)?, journal_bytes);
        assert_eq!(super::super::get_current_version(), 95);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn schema94_ambiguous_live_or_frozen_history_refuses_before_any_data_writes() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        let healthy = app.join("profiles/early/sessions.json");
        let late = app.join("profiles/late/sessions.json");
        let journal = app.join(crate::session::purge_owners::FILE_NAME);
        let marker = app.join(super::super::VERSION_FILE);
        fs::create_dir_all(healthy.parent().unwrap())?;
        fs::create_dir_all(late.parent().unwrap())?;
        let healthy_bytes = br#" [{"id":"a","view":"structured","unresolved_launch":{"launch_id":"l","plugin":"p"}}] "#;
        let journal_bytes = br#" {"version":3,"owners":[]} "#;
        let mut preview = old_instance();
        preview["terminal_handoff"]
            .as_object_mut()
            .unwrap()
            .remove("preserve_native_history");
        // Missing history is ambiguous without any preview gate, too.
        let missing = serde_json::to_vec_pretty(&json!([preview]))?;
        preview["terminal_handoff"]["source_conversation"]["unresolved_launch"]
            ["capture_current"] = json!(true);
        let preview_journal =
            serde_json::to_vec_pretty(&json!({"version": 3, "owners": [frozen_owner(&preview)]}))?;
        let mut invalid = old_instance();
        invalid["terminal_handoff"]["preserve_native_history"] = Value::Null;
        let invalid_decision = serde_json::to_vec_pretty(&json!([invalid]))?;
        invalid["terminal_handoff"]["preserve_native_history"] = json!(false);
        invalid["terminal_handoff"]["target_generation"] = json!(5_000_000_001_u64);
        let invalid = serde_json::to_vec_pretty(&json!([invalid]))?;
        let transaction = crate::daemon::lifecycle::Transaction::acquire_blocking_for(
            std::time::Duration::from_secs(1),
        )?;
        let serve = crate::daemon::serve_lock::try_lock_serve()?.unwrap();

        for (path, bytes, cause) in [
            (&late, missing.as_slice(), "session row 0"),
            (
                &journal,
                preview_journal.as_slice(),
                "pending purge owner 0",
            ),
            (
                &late,
                invalid_decision.as_slice(),
                "explicit boolean preserve_native_history",
            ),
            (&late, invalid.as_slice(), "target generation exceeds"),
            (&late, b"[{\"terminal_handoff\":", "unreadable session list"),
            (&journal, b"{\xff", "reading"),
        ] {
            fs::write(&healthy, healthy_bytes)?;
            fs::write(&late, b"[]")?;
            fs::write(&journal, journal_bytes)?;
            fs::write(&marker, b" 94\n")?;
            fs::write(path, bytes)?;
            for explicit in [false, true] {
                let error = super::super::run_migrations_under_exclusion(
                    None,
                    explicit,
                    &transaction,
                    &serve,
                )
                .unwrap_err();
                let error = format!("{error:#}");
                assert!(
                    error.contains("Cannot prove terminal handoff history at schema 94"),
                    "{error}"
                );
                assert!(error.contains(cause), "{error}");
                assert_eq!(fs::read(&healthy)?, healthy_bytes);
                assert_eq!(fs::read(&late)?, if path == &late { bytes } else { b"[]" });
                assert_eq!(
                    fs::read(&journal)?,
                    if path == &journal {
                        bytes
                    } else {
                        journal_bytes
                    }
                );
                assert_eq!(fs::read(&marker)?, b" 94\n");
                for data in [&healthy, &late, &journal] {
                    assert!(crate::session::migration_backups(data)?.is_empty());
                }
            }
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn schema95_repair_checks_duplicate_journal_keys_before_rewriting_any_profile() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        let sessions = app.join("sessions.json");
        let journal = app.join(crate::session::purge_owners::FILE_NAME);
        let sessions_bytes = br#" [{"id":"a","view":"structured","unresolved_launch":{"launch_id":"l","plugin":"p"}}] "#;
        let journal_bytes = br#"{"version":3,"owners":[{"request":{"instance":{"view":"structured","future":null,"fut\u0075re":false}}}]}"#;
        fs::write(&sessions, sessions_bytes)?;
        fs::write(&journal, journal_bytes)?;
        super::super::set_version(95)?;
        let transaction = crate::daemon::lifecycle::Transaction::acquire_blocking_for(
            std::time::Duration::from_secs(1),
        )?;
        let serve = crate::daemon::serve_lock::try_lock_serve()?.unwrap();

        for explicit in [false, true] {
            let error =
                super::super::run_migrations_under_exclusion(None, explicit, &transaction, &serve)
                    .unwrap_err();
            assert!(format!("{error:#}").contains("duplicate object key \"future\""));
            assert_eq!(fs::read(&sessions)?, sessions_bytes);
            assert_eq!(fs::read(&journal)?, journal_bytes);
            assert_eq!(fs::read(app.join(super::super::VERSION_FILE))?, b"95");
            assert!(crate::session::migration_backups(&sessions)?.is_empty());
            assert!(crate::session::migration_backups(&journal)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn profile_replacement_during_journal_lock_wait_refuses_completion() -> Result<()> {
        use std::sync::mpsc;
        use std::time::Duration;
        let app = tempfile::tempdir()?;
        let profile = app.path().join("profiles/default");
        fs::create_dir_all(&profile)?;
        fs::write(
            profile.join("sessions.json"),
            br#"[{"id":"a","unresolved_launch":{"launch_id":"l","plugin":"p"}}]"#,
        )?;
        fs::write(
            app.path().join(crate::session::purge_owners::FILE_NAME),
            br#"{"version":3,"owners":[]}"#,
        )?;
        let root = crate::session::AnchoredDir::open(app.path())?;
        let journal = root.bind_file(crate::session::purge_owners::FILE_NAME.as_ref())?;
        let (lock, lock_path) = journal.open_sidecar()?;
        let guard = crate::session::acquire_open_storage_flock(lock, &lock_path)?;
        let (ready, inspected) = mpsc::sync_channel(0);
        let worker_app = app.path().to_owned();
        let worker = std::thread::spawn(move || {
            run_in_before_journal(&worker_app, || ready.send(()).unwrap())
        });
        // Every profile was inspected, but the worker cannot complete its journal pass
        // while this guard is held. Replace the profile in that causally held window.
        inspected.recv_timeout(Duration::from_secs(5))?;
        fs::rename(&profile, app.path().join("displaced"))?;
        fs::create_dir(&profile)?;
        let replacement = br#"[{"id":"a","unresolved_launch":{"launch_id":"l","plugin":"p","capture_current":false,"capture_current":true}}]"#;
        fs::write(profile.join("sessions.json"), replacement)?;
        drop(guard);
        let error = worker
            .join()
            .expect("migration worker panicked")
            .unwrap_err();
        assert!(format!("{error:#}").contains("changed after inspection"));
        assert_eq!(fs::read(profile.join("sessions.json"))?, replacement);
        Ok(())
    }

    #[test]
    fn final_revalidation_detects_retargeted_session_file_reference() -> Result<()> {
        let app = tempfile::tempdir()?;
        let profile = app.path().join("profile");
        fs::create_dir(&profile)?;
        let first = app.path().join("first.json");
        let second = app.path().join("second.json");
        fs::write(
            &first,
            br#"[{"id":"a","unresolved_launch":{"launch_id":"l","plugin":"p"}}]"#,
        )?;
        let path = profile.join("sessions.json");
        std::os::unix::fs::symlink(&first, &path)?;
        let inspected = visit_sessions(&path, Pass::Apply)?;
        inspected.verify()?;
        let replacement = br#"[{"id":"a","unresolved_launch":["l","p",true]}]"#;
        fs::write(&second, replacement)?;
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&second, &path)?;
        assert!(inspected.verify().is_err());
        assert_eq!(fs::read(&second)?, replacement);
        Ok(())
    }

    #[test]
    fn migration_backup_stays_bound_and_keeps_the_exact_inspected_bytes() -> Result<()> {
        let app = tempfile::tempdir()?;
        let profile = app.path().join("profile");
        let moved = app.path().join("moved");
        fs::create_dir(&profile)?;
        let root = crate::session::AnchoredDir::open(&profile)?;
        fs::write(
            profile.join("sessions.json"),
            b"newer bytes are not the inspected snapshot",
        )?;
        fs::rename(&profile, &moved)?;
        fs::create_dir(&profile)?;
        for _ in 0..12 {
            crate::session::backup_bound_migration_bytes(
                &root,
                "sessions.json".as_ref(),
                b"exact inspected bytes",
            )?;
        }
        assert_eq!(fs::read_dir(&profile)?.count(), 0);
        let backups = crate::session::migration_backups(&moved.join("sessions.json"))?;
        assert!(!backups.is_empty());
        assert!(
            backups.len() < 12,
            "existing backup retention must remain bounded"
        );
        for (_, backup) in backups {
            assert_eq!(fs::read(backup)?, b"exact inspected bytes");
        }
        Ok(())
    }

    #[test]
    fn revoked_gate_survives_full_instance_reload_and_save() -> Result<()> {
        let app = tempfile::tempdir()?;
        let sessions = app.path().join("sessions.json");
        let mut old = serde_json::to_value(crate::session::Instance::new("legacy", "/tmp"))?;
        old["unresolved_launch"] = json!({"launch_id": "recorded", "plugin": "recorded-owner"});
        let missing: crate::session::Instance = serde_json::from_value(old.clone())?;
        assert_eq!(
            serde_json::to_value(&missing)?["unresolved_launch"]["capture_current"],
            false
        );
        fs::write(&sessions, serde_json::to_vec(&json!([old]))?)?;
        migrate_sessions(&sessions)?;
        let rows: Vec<crate::session::Instance> = serde_json::from_slice(&fs::read(&sessions)?)?;
        let saved = serde_json::to_value(&rows[0])?;
        assert_eq!(saved["id"], old["id"]);
        assert_eq!(
            saved["unresolved_launch"],
            json!({
                "launch_id": "recorded", "plugin": "recorded-owner", "capture_current": false
            })
        );
        Ok(())
    }

    #[test]
    fn migrates_healthy_rows_without_collapsing_opaque_or_unrelated_damaged_evidence() -> Result<()>
    {
        let app = tempfile::tempdir()?;
        let path = app.path().join("sessions.json");
        let bytes = br#" [null, 7, {"broken":"kept","broken":false},
            {"id":"a","meta":{"unresolved_launch":{"capture_current":false,"capture_current":true}},
             "unresolved_launch":{"launch_id":"l","plugin":"p"}}] "#;
        fs::write(&path, bytes)?;
        migrate_sessions(&path)?;
        let expected = String::from_utf8(bytes.to_vec())?.replace(
            "\"launch_id\":\"l\",\"plugin\":\"p\"}",
            "\"launch_id\":\"l\",\"plugin\":\"p\",\"capture_current\":false}",
        );
        assert_eq!(fs::read(&path)?, expected.as_bytes());
        let backups = crate::session::migration_backups(&path)?;
        assert_eq!(fs::read(&backups[0].1)?, bytes);
        migrate_sessions(&path)?;
        assert_eq!(fs::read(&path)?, expected.as_bytes());
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn schema93_capture_ambiguity_refuses_startup_without_exposing_permission() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        let path = app.join("profiles/default/sessions.json");
        fs::create_dir_all(path.parent().unwrap())?;
        for record in [
            r#"{"id":"a","view":"terminal","unresolved_launch":{"launch_id":"l","plugin":"p","capture_current":false,"capture_current":true}}"#,
            r#"{"id":"a","native_birth_checkpoint":{"prior":{"unresolved_launch":{"launch_id":"l","plugin":"p","capture_current":false,"capture_current":true}}}}"#,
            r#"{"id":"a","terminal_handoff":{"source_conversation":{"unresolved_launch":{"launch_id":"l","plugin":"p"}},"source_conversation":{"unresolved_launch":{"launch_id":"other","plugin":"p","capture_current":true}}}}"#,
            r#"{"id":"a","prior_tool_session_ids":{"p":{"unresolved_launch":{"launch_id":"l","plugin":"p","capture_current":"true"}}}}"#,
            r#"{"id":"a","unresolved_launch":["l","p",true]}"#,
            r#"{"id":"a","unresolved_launch":null,"unresolved_launch":["l","p",true]}"#,
            r#"{"id":"a","unresolved_launch":{"launch_id":"l","plugin":"p"}},{"id":"b","id":"a"}"#,
            r#"{"id":"b","id":"a"},{"id":"a","unresolved_launch":{"launch_id":"l","plugin":"p"}}"#,
        ] {
            let bytes = format!("[{record}]").into_bytes();
            fs::write(&path, &bytes)?;
            super::super::set_version(93)?;
            let error = super::super::run_migrations().unwrap_err();
            let error = format!("{error:#}");
            assert!(
                error.contains("Ambiguous unresolved launch capture"),
                "{error}"
            );
            assert!(
                error.contains("Repair") && error.contains("aoe migrate"),
                "{error}"
            );
            assert_eq!(super::super::get_current_version(), 93);
            assert_eq!(fs::read(&path)?, bytes);
            assert!(crate::session::migration_backups(&path)?.is_empty());
        }
        // The same refusal protects the frozen request before its typed decoder can
        // choose a last-wins capture_current value from duplicate JSON keys.
        fs::write(&path, b"[]")?;
        let journal = app.join(crate::session::purge_owners::FILE_NAME);
        let bytes = br#"{"version":3,"owners":[{"request":{"instance":{"id":"a","unresolved_launch":{"launch_id":"l","plugin":"p","capture_current":false,"capture_current":true}}}}]}"#;
        fs::write(&journal, bytes)?;
        let error = super::super::run_migrations().unwrap_err();
        assert!(format!("{error:#}").contains("Ambiguous unresolved launch capture"));
        assert_eq!(super::super::get_current_version(), 93);
        assert_eq!(fs::read(&journal)?, bytes);
        assert!(crate::session::migration_backups(&journal)?.is_empty());
        Ok(())
    }

    #[test]
    fn keeps_current_permissions_and_malformed_or_ambiguous_evidence() -> Result<()> {
        let app = tempfile::tempdir()?;
        let sessions = app.path().join("sessions.json");
        let journal = app.path().join(crate::session::purge_owners::FILE_NAME);
        for gate in [json!(true), json!(false), json!("invalid"), Value::Null] {
            let mut row = old_instance();
            row["unresolved_launch"]["capture_current"] = gate.clone();
            let before = serde_json::to_vec(&json!([row]))?;
            fs::write(&sessions, &before)?;
            if gate.is_boolean() {
                migrate_sessions(&sessions)?;
                let after: Value = serde_json::from_slice(&fs::read(&sessions)?)?;
                assert_eq!(after[0]["unresolved_launch"]["capture_current"], gate);
            } else {
                assert!(migrate_sessions(&sessions).is_err());
                assert_eq!(fs::read(&sessions)?, before);
            }
        }
        for bytes in [b"[\xff]".as_slice(), b"not json"] {
            fs::write(&sessions, bytes)?;
            migrate_sessions(&sessions)?;
            assert_eq!(fs::read(&sessions)?, bytes);
        }
        for bytes in [
            br#"[{"id":"same","unresolved_launch":{"launch_id":"l","plugin":"p"}},{"id":"same"}]"#
                .as_slice(),
            br#"[{"unresolved_launch":{"launch_id":"l","plugin":"p"}}]"#,
            br#"[{"id":"a","unresolved_launch":{"launch_id":"l","plugin":"p","plugin":"q"}}]"#,
        ] {
            fs::write(&sessions, bytes)?;
            assert!(migrate_sessions(&sessions).is_err());
            assert_eq!(fs::read(&sessions)?, bytes);
        }
        for document in [
            json!({"version": 999, "owners": []}),
            json!({"version": 3, "owners": [{"token": "t", "session_id": "other", "request": {
                "session_id": "0123456789abcdef", "instance": old_instance()
            }}]}),
            json!({"version": 3, "owners": [null]}),
            json!({"version": 3, "owners": [
                {"token": "t", "session_id": "0123456789abcdef", "request": {
                    "session_id": "0123456789abcdef", "instance": old_instance()
                }},
                {"token": "t", "session_id": "0123456789abcdef", "request": {
                    "session_id": "0123456789abcdef", "instance": old_instance()
                }}
            ]}),
        ] {
            let bytes = serde_json::to_vec(&document)?;
            fs::write(&journal, &bytes)?;
            migrate_journal(app.path())?;
            assert_eq!(fs::read(&journal)?, bytes);
        }
        let duplicate = br#"{"version":3,"owners":[],"owners":[{"token":"t"}]}"#;
        fs::write(&journal, duplicate)?;
        migrate_journal(app.path())?;
        assert_eq!(fs::read(&journal)?, duplicate);
        fs::write(&journal, b"{\xff}")?;
        migrate_journal(app.path())?;
        assert_eq!(fs::read(&journal)?, b"{\xff}");
        Ok(())
    }
}
