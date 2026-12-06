//! Existing project text files: versioned reads and confined atomic saves.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime};

use axum::extract::{rejection::JsonRejection, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::diff::{SessionFileResponse, SessionFileScope, MAX_CONTENTS_BYTES};
use crate::containers::container_interface::InspectedContainer;
use crate::server::api::file_provenance::{self, Confined};
use crate::server::api::{api_error, cityhall_block, find_instance, read_only_block};
use crate::server::AppState;
use crate::session::anchored_fs::{FileExchange, FileExchangeResult, FileExchangeUncertain};
use crate::session::{AnchoredDir, Instance};

// Serialize dashboard saves even when two Sessions share a Working directory.
static SAVES: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
type FileError = (StatusCode, &'static str);
const EXCHANGE_UNSUPPORTED: &str = "This filesystem does not support atomic file replacement";

#[derive(Debug, thiserror::Error)]
#[error("{1}")]
struct SaveError(StatusCode, String);

impl From<FileError> for SaveError {
    fn from((status, message): FileError) -> Self {
        Self(status, message.into())
    }
}

#[derive(Deserialize)]
pub struct SaveSessionFileRequest {
    pub path: String,
    pub version: String,
    pub content: String,
}

fn io_error(error: std::io::Error) -> FileError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => (StatusCode::FORBIDDEN, "Permission denied"),
        std::io::ErrorKind::NotFound => (
            StatusCode::CONFLICT,
            "File moved or deleted; reload before saving",
        ),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "File operation failed"),
    }
}

fn version(bytes: &[u8], path: &FsPath, metadata: &cap_std::fs::Metadata) -> String {
    use cap_std::fs::MetadataExt;
    let mut hash = Sha256::new();
    hash.update(path.as_os_str().as_encoded_bytes());
    hash.update(format!(
        "{}:{}:{}:{:?}:{:?}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.modified(),
        metadata.permissions()
    ));
    hash.update(bytes);
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn project_file(roots: &[PathBuf], path: &FsPath) -> Result<Confined, FileError> {
    let roots: Vec<_> = roots.iter().filter_map(|p| p.canonicalize().ok()).collect();
    file_provenance::confine_path(&roots, || Ok(Default::default()), path)
}

#[cfg(not(test))]
const INSPECT_TTL: Duration = Duration::from_secs(5);
#[cfg(test)]
const INSPECT_TTL: Duration = Duration::from_secs(3600);
// Polls only: a save always inspects the container fresh.
static INSPECTS: LazyLock<
    parking_lot::Mutex<HashMap<String, (Instant, Option<InspectedContainer>)>>,
> = LazyLock::new(Default::default);

#[cfg(test)]
type InspectHook = Box<dyn Fn(&str) -> Option<InspectedContainer>>;
#[cfg(test)]
thread_local! {
    static INSPECT_HOOK: std::cell::RefCell<Option<InspectHook>> = const { std::cell::RefCell::new(None) };
}

fn inspect_fresh(id: &str) -> Option<InspectedContainer> {
    #[cfg(test)]
    if let Some(inspected) = INSPECT_HOOK.with_borrow(|hook| hook.as_ref().map(|hook| hook(id))) {
        return inspected;
    }
    crate::containers::DockerContainer::from_session_id(id)
        .inspect()
        .ok()
        .flatten()
}

fn inspect_container(id: &str, cached: bool) -> Option<InspectedContainer> {
    if !cached {
        return inspect_fresh(id);
    }
    if let Some((at, inspected)) = INSPECTS.lock().get(id) {
        if at.elapsed() < INSPECT_TTL {
            return inspected.clone();
        }
    }
    let inspected = inspect_fresh(id);
    let mut inspects = INSPECTS.lock();
    inspects.retain(|_, (at, _)| at.elapsed() < INSPECT_TTL);
    inspects.insert(id.into(), (Instant::now(), inspected.clone()));
    inspected
}

fn sandbox_reason(instance: &Instance, canonical: &FsPath, cached: bool) -> Option<&'static str> {
    if !instance.is_sandboxed() {
        return None;
    }
    let Some(container) = inspect_container(&instance.id, cached) else {
        return Some("Cannot verify this Sandbox's shared files");
    };
    if instance
        .sandbox_info
        .as_ref()
        .and_then(|info| info.container_id.as_deref())
        != Some(container.id.as_str())
    {
        return Some("Cannot verify this Sandbox's shared files");
    }
    sandbox_mount_reason(&container, canonical)
}

fn sandbox_mount_reason(
    container: &InspectedContainer,
    canonical: &FsPath,
) -> Option<&'static str> {
    let bind = container
        .bind_mounts
        .iter()
        .filter_map(|bind| {
            let host = FsPath::new(&bind.host_path).canonicalize().ok()?;
            let relative = canonical.strip_prefix(&host).ok()?;
            Some((bind, relative, host.components().count()))
        })
        .max_by_key(|(_, _, depth)| *depth);
    let Some((bind, relative, _)) = bind else {
        return Some("This file is not shared with the Sandbox");
    };
    if relative.as_os_str().is_empty() {
        return Some("This file is mounted separately in the Sandbox");
    }
    let container_path = FsPath::new(&bind.container_path).join(relative);
    let mapped = crate::containers::container_interface::host_path_for_mounts(
        &container.bind_mounts,
        container
            .ordinary_mounts
            .iter()
            .chain(&container.opaque_mounts)
            .filter_map(|mount| mount.container_path.to_str()),
        &container_path,
        true,
    );
    let shared = mapped
        .and_then(|path| path.canonicalize().ok())
        .is_some_and(|path| path == canonical);
    if bind.read_only {
        Some("The Sandbox mounts this folder read-only")
    } else if !shared {
        Some("The Sandbox uses a separate volume for this folder")
    } else {
        None
    }
}

fn exchange_reason(confined: &Confined) -> Option<&'static str> {
    let support = || -> anyhow::Result<bool> {
        let root = AnchoredDir::open(&confined.root)?;
        let relative = confined.canonical.strip_prefix(&confined.root)?;
        root.child(relative.parent().unwrap_or(FsPath::new("")))?
            .supports_file_exchange()
    };
    match support() {
        Ok(true) => None,
        Ok(false) => Some(EXCHANGE_UNSUPPORTED),
        Err(_) => Some("Cannot verify atomic file replacement in this folder"),
    }
}

fn opened_file_version(file: &mut std::fs::File, path: &FsPath) -> anyhow::Result<Option<String>> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    let before = file.metadata()?;
    let mut bytes = Vec::new();
    file.take(MAX_CONTENTS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    if bytes.len() > MAX_CONTENTS_BYTES
        || before.len() != after.len()
        || before.modified()? != after.modified()?
        || before.permissions() != after.permissions()
    {
        return Ok(None);
    }
    Ok(Some(version(
        &bytes,
        path,
        &cap_std::fs::Metadata::from_just_metadata(after),
    )))
}

fn publication_error(error: anyhow::Error) -> SaveError {
    tracing::warn!(target: "http.api.sessions", %error, "file save failed");
    if error.downcast_ref::<FileExchangeUncertain>().is_none() {
        if let Some(error) = error.downcast_ref::<std::io::Error>() {
            if crate::process::exchange_unsupported(error) {
                return (StatusCode::FORBIDDEN, EXCHANGE_UNSUPPORTED).into();
            }
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) {
                return io_error(std::io::Error::from(error.kind())).into();
            }
        }
        return match error.downcast::<SaveError>() {
            Ok(error) => error,
            Err(error) => SaveError(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("File save failed: {error:#}"),
            ),
        };
    }
    SaveError(StatusCode::INTERNAL_SERVER_ERROR,
        format!("Could not confirm file save: {error:#}. Your edits are kept; check the file before retrying."))
}

/// A confined file's content, edit version, and why editing is refused, if it is.
struct Snapshot {
    read: file_provenance::FileRead,
    version: Option<String>,
    disabled: Option<&'static str>,
}

#[derive(Clone, Copy)]
struct Kind {
    is_binary: bool,
    truncated: bool,
    valid_utf8: bool,
}

impl Kind {
    fn editable(self) -> bool {
        !self.truncated && !self.is_binary && self.valid_utf8
    }
}

fn edit_disabled(
    roots: &[PathBuf],
    confined: &Confined,
    read_only: bool,
    probe_exchange: bool,
    kind: Kind,
    permissions_readonly: bool,
    sandbox: impl FnOnce() -> Option<&'static str>,
) -> Option<&'static str> {
    if read_only {
        Some("The dashboard is read-only")
    } else if kind.truncated {
        Some("File exceeds the 5 MB editing limit")
    } else if kind.is_binary {
        Some("Binary files cannot be edited")
    } else if !kind.valid_utf8 {
        Some("Only UTF-8 text files can be edited")
    } else if project_file(roots, &confined.canonical).is_err() {
        Some("Files outside the Session's project are read-only")
    } else if permissions_readonly {
        Some("File permissions are read-only")
    } else {
        sandbox().or_else(|| probe_exchange.then(|| exchange_reason(confined)).flatten())
    }
}

fn snapshot(
    roots: &[PathBuf],
    confined: &Confined,
    instance: Option<&Instance>,
    read_only: bool,
    probe_exchange: bool,
) -> Result<Snapshot, FileError> {
    let read = file_provenance::read_confined(confined, MAX_CONTENTS_BYTES)?;
    let kind = Kind {
        is_binary: read.is_binary,
        truncated: read.truncated,
        valid_utf8: read.valid_utf8,
    };
    let disabled = edit_disabled(
        roots,
        confined,
        read_only,
        probe_exchange,
        kind,
        read.metadata.permissions().readonly(),
        || instance.and_then(|inst| sandbox_reason(inst, &confined.canonical, false)),
    );
    let version = kind
        .editable()
        .then(|| version(read.content.as_bytes(), &confined.canonical, &read.metadata));
    Ok(Snapshot {
        read,
        version,
        disabled,
    })
}

const POLL_CACHE_MAX: usize = 64;
const RACY_NS: i128 = 2_000_000_000;

/// The opened file's identity and timestamps; any change invalidates a cached version.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    mode: u32,
}

impl Stamp {
    fn of(metadata: &cap_std::fs::Metadata) -> Self {
        use cap_std::fs::MetadataExt;
        let ns = |secs: i64, nanos: i64| i128::from(secs) * 1_000_000_000 + i128::from(nanos);
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            len: metadata.len(),
            mtime_ns: ns(metadata.mtime(), metadata.mtime_nsec()),
            ctime_ns: ns(metadata.ctime(), metadata.ctime_nsec()),
            mode: metadata.mode(),
        }
    }

    /// A write within the timestamp granularity of `now` could leave the stamp unchanged.
    fn racy(&self, now: SystemTime) -> bool {
        let now_ns = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as i128);
        self.mtime_ns.max(self.ctime_ns) >= now_ns - RACY_NS
    }
}

#[derive(Clone)]
struct Polled {
    stamp: Stamp,
    kind: Kind,
    version: Option<String>,
}

// Polls only: a save always hashes the file fresh.
static FILE_POLLS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Polled>>> =
    LazyLock::new(Default::default);

#[cfg(test)]
thread_local! {
    static POLL_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn stat_stamp(confined: &Confined) -> Result<Stamp, FileError> {
    let (_, metadata) = file_provenance::open_confined(confined)?;
    Ok(Stamp::of(&metadata))
}

fn hash_polled(confined: &Confined, before: Stamp, now: SystemTime) -> Result<Polled, FileError> {
    #[cfg(test)]
    POLL_READS.with(|reads| reads.set(reads.get() + 1));
    let read = file_provenance::read_confined(confined, MAX_CONTENTS_BYTES)?;
    let kind = Kind {
        is_binary: read.is_binary,
        truncated: read.truncated,
        valid_utf8: read.valid_utf8,
    };
    let version = kind
        .editable()
        .then(|| version(read.content.as_bytes(), &confined.canonical, &read.metadata));
    let stamp = Stamp::of(&read.metadata);
    let polled = Polled {
        stamp,
        kind,
        version,
    };
    if stamp == before && !stamp.racy(now) && stat_stamp(confined)? == stamp {
        let mut polls = FILE_POLLS.lock();
        if polls.len() >= POLL_CACHE_MAX && !polls.contains_key(&confined.canonical) {
            if let Some(evicted) = polls.keys().next().cloned() {
                polls.remove(&evicted);
            }
        }
        polls.insert(confined.canonical.clone(), polled.clone());
    }
    Ok(polled)
}

/// `version_only` poll of an editable file: skips the read and hash while the opened
/// file's stamp is unchanged. Content-independent checks still run on every poll.
fn poll_snapshot(
    roots: &[PathBuf],
    confined: &Confined,
    instance: Option<&Instance>,
    read_only: bool,
    now: SystemTime,
) -> Result<SessionFileResponse, FileError> {
    let (_, metadata) = file_provenance::open_confined(confined)?;
    let stamp = Stamp::of(&metadata);
    let hit = FILE_POLLS
        .lock()
        .get(&confined.canonical)
        .filter(|polled| polled.stamp == stamp)
        .cloned();
    let polled = match hit {
        Some(polled) => polled,
        None => hash_polled(confined, stamp, now)?,
    };
    let disabled = edit_disabled(
        roots,
        confined,
        read_only,
        false,
        polled.kind,
        metadata.permissions().readonly(),
        || instance.and_then(|inst| sandbox_reason(inst, &confined.canonical, true)),
    );
    Ok(SessionFileResponse {
        content: String::new(),
        is_binary: polled.kind.is_binary,
        truncated: polled.kind.truncated,
        version: polled.version,
        edit_disabled_reason: disabled.map(String::from),
    })
}

pub(super) fn read_file_snapshot(
    roots: &[PathBuf],
    confined: &Confined,
    instance: Option<&Instance>,
    read_only: bool,
    editing: bool,
    version_only: bool,
) -> Result<SessionFileResponse, FileError> {
    if editing && version_only {
        return poll_snapshot(roots, confined, instance, read_only, SystemTime::now());
    }
    let (read, version, disabled) = if editing {
        let Snapshot {
            read,
            version,
            disabled,
        } = snapshot(roots, confined, instance, read_only, true)?;
        (read, version, disabled)
    } else {
        let read = file_provenance::read_confined(confined, MAX_CONTENTS_BYTES)?;
        (read, None, None)
    };
    Ok(SessionFileResponse {
        content: if version_only {
            String::new()
        } else {
            read.content
        },
        is_binary: read.is_binary,
        truncated: read.truncated,
        version,
        edit_disabled_reason: disabled.map(String::from),
    })
}

fn save_file(
    roots: &[PathBuf],
    instance: &Instance,
    request: SaveSessionFileRequest,
) -> Result<(), SaveError> {
    use cap_std::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    const CHANGED: FileError = (
        StatusCode::CONFLICT,
        "File changed on disk. Copy your edits or reload",
    );
    if request.content.len() > MAX_CONTENTS_BYTES || request.content.contains('\0') {
        return Err((
            StatusCode::BAD_REQUEST,
            "Only UTF-8 text files up to 5 MB can be saved",
        )
            .into());
    }
    let path = FsPath::new(&request.path);
    let confined = project_file(roots, path)?;
    // Outside `SAVES`: a runtime probe can take a minute. The caller's instance
    // lock keeps the container from being replaced before publication.
    if let Some(reason) = sandbox_reason(instance, &confined.canonical, false) {
        return Err((StatusCode::FORBIDDEN, reason).into());
    }
    let _save = SAVES.lock();
    // Revalidate while the draft stage is private; verify the displaced inode after exchange.
    let check = || -> Result<std::fs::Permissions, FileError> {
        let current = project_file(roots, path)?;
        if current.canonical != confined.canonical {
            return Err(CHANGED);
        }
        let current = snapshot(roots, &current, None, false, false).map_err(|_| CHANGED)?;
        if current.version.as_deref() != Some(request.version.as_str()) {
            return Err(CHANGED);
        }
        if let Some(reason) = current.disabled {
            return Err((StatusCode::FORBIDDEN, reason));
        }
        Ok(std::fs::Permissions::from_mode(
            current.read.metadata.mode() & 0o777,
        ))
    };
    let permissions = check()?;
    let relative = confined
        .canonical
        .strip_prefix(&confined.root)
        .map_err(|_| (StatusCode::FORBIDDEN, "Path escapes project"))?;
    // Atomic replacement also needs the target's own write permission, including ACLs.
    let directory =
        cap_std::fs::Dir::open_ambient_dir(&confined.root, cap_std::ambient_authority())
            .map_err(io_error)?;
    use cap_std::fs::OpenOptionsExt;
    directory
        .open_with(
            relative,
            cap_std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK),
        )
        .map_err(io_error)?;
    let root = AnchoredDir::open(&confined.root)
        .map_err(|_| (StatusCode::FORBIDDEN, "Project directory is unavailable"))?;
    let parent = root
        .child(relative.parent().unwrap_or(FsPath::new("")))
        .map_err(|_| (StatusCode::FORBIDDEN, "Cannot open file directory"))?;
    let validate = || {
        check()
            .map(drop)
            .map_err(|error| SaveError::from(error).into())
    };
    let file_version = |file: &mut std::fs::File| opened_file_version(file, &confined.canonical);
    match parent.exchange_file(
        FsPath::new(relative.file_name().ok_or((StatusCode::FORBIDDEN, "Cannot replace project root"))?),
        &mut request.content.as_bytes(),
        permissions,
        FileExchange { validate: &validate, version: &file_version, expected: &request.version },
    ).map_err(publication_error)? {
        FileExchangeResult::Saved => Ok(()),
        FileExchangeResult::Conflict { preserved: None } => Err(CHANGED.into()),
        FileExchangeResult::Conflict { preserved: Some(path) } => Err(SaveError(
            StatusCode::CONFLICT,
            format!("File changed during save. A displaced version was preserved at {}. The .aoe-copy-* alias can be deleted after inspecting the conflict file. Copy your edits or reload.", path.display()),
        )),
    }
}

pub async fn save_session_file(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<SaveSessionFileRequest>, JsonRejection>,
) -> Response {
    if let Some(response) = read_only_block(&state).or_else(|| cityhall_block(&state)) {
        return response;
    }
    let Json(request) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let scope = match SessionFileScope::of(&state, &id).await {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    // Keep one Sandbox through publication, even if the request is cancelled.
    let guard = state.instance_lock(&id).await.lock_owned().await;
    let Some(instance) = find_instance(&state, &id).await else {
        return crate::server::api::session_not_found();
    };
    match tokio::task::spawn_blocking(move || {
        let _guard = guard;
        save_file(&scope.roots, &instance, request)
    })
    .await
    {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(SaveError(status, message))) => api_error(status, "file_save", message),
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, "file save panicked");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "File save failed",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::anchored_fs::ResetExchangeHooks;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> (tempfile::TempDir, Vec<PathBuf>, Instance) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let instance = Instance::new("editor", root.to_str().unwrap());
        (dir, vec![root], instance)
    }

    fn snapshot(roots: &[PathBuf], instance: &Instance, path: &str) -> SessionFileResponse {
        let confined = project_file(roots, FsPath::new(path)).unwrap();
        read_file_snapshot(roots, &confined, Some(instance), false, true, false).unwrap()
    }

    fn request(path: &str, version: &str, content: &str) -> SaveSessionFileRequest {
        SaveSessionFileRequest {
            path: path.into(),
            version: version.into(),
            content: content.into(),
        }
    }

    fn poll_at(
        roots: &[PathBuf],
        instance: &Instance,
        path: &str,
        now: SystemTime,
    ) -> Result<SessionFileResponse, FileError> {
        let confined = project_file(roots, FsPath::new(path))?;
        poll_snapshot(roots, &confined, Some(instance), false, now)
    }

    fn cacheable() -> SystemTime {
        SystemTime::now() + Duration::from_secs(60)
    }

    fn poll_reads() -> usize {
        POLL_READS.get()
    }

    #[test]
    fn unchanged_polls_skip_the_read_and_match_the_save_version() {
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let first = poll_at(&roots, &instance, "a.txt", cacheable()).unwrap();
        let reads = poll_reads();
        let second = poll_at(&roots, &instance, "a.txt", cacheable()).unwrap();
        assert_eq!(poll_reads(), reads, "a hit must not read the file");
        assert_eq!(first.version, second.version);
        assert_eq!(
            first.version,
            snapshot(&roots, &instance, "a.txt").version,
            "poll and save versions must agree"
        );
        save_file(
            &roots,
            &instance,
            request("a.txt", second.version.as_deref().unwrap(), "saved"),
        )
        .unwrap();
    }

    #[test]
    fn a_changed_file_is_never_served_from_the_poll_cache() {
        let (_dir, roots, instance) = fixture();
        for action in ["edit", "replace", "delete", "chmod"] {
            let target = roots[0].join("a.txt");
            fs::write(&target, "original").unwrap();
            let before = poll_at(&roots, &instance, "a.txt", cacheable()).unwrap();
            poll_at(&roots, &instance, "a.txt", cacheable()).unwrap();
            match action {
                "edit" => fs::write(&target, "a longer edit").unwrap(),
                "replace" => {
                    fs::write(roots[0].join("b.txt"), "original").unwrap();
                    fs::rename(roots[0].join("b.txt"), &target).unwrap();
                }
                "delete" => fs::remove_file(&target).unwrap(),
                _ => fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap(),
            }
            let after = poll_at(&roots, &instance, "a.txt", cacheable());
            if action == "delete" {
                assert_eq!(after.err().map(|e| e.0), Some(StatusCode::NOT_FOUND));
                continue;
            }
            let after = after.unwrap();
            assert_ne!(after.version, before.version, "{action}");
            if action == "chmod" {
                assert!(after.edit_disabled_reason.is_some());
            }
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    #[test]
    fn a_just_written_file_is_never_admitted_to_the_poll_cache() {
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        for _ in 0..2 {
            let reads = poll_reads();
            poll_at(&roots, &instance, "a.txt", SystemTime::now()).unwrap();
            assert_eq!(poll_reads(), reads + 1, "a racy stamp must be rehashed");
        }
    }

    #[test]
    fn a_same_size_edit_with_restored_mtime_is_seen_by_the_next_poll() {
        let (_dir, roots, instance) = fixture();
        let target = roots[0].join("a.txt");
        fs::write(&target, "original").unwrap();
        let modified = fs::metadata(&target).unwrap().modified().unwrap();
        let before = poll_at(&roots, &instance, "a.txt", SystemTime::now()).unwrap();
        fs::write(&target, "0riginal").unwrap();
        fs::File::options()
            .write(true)
            .open(&target)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let after = poll_at(&roots, &instance, "a.txt", SystemTime::now()).unwrap();
        assert_ne!(after.version, before.version);
    }

    #[test]
    fn a_cached_stamp_is_invalidated_by_ctime_alone() {
        use std::os::unix::fs::MetadataExt;
        let (_dir, roots, instance) = fixture();
        let target = roots[0].join("a.txt");
        fs::write(&target, "original").unwrap();
        let modified = fs::metadata(&target).unwrap().modified().unwrap();
        let before = poll_at(&roots, &instance, "a.txt", cacheable()).unwrap();
        let ctime = |m: &fs::Metadata| (m.ctime(), m.ctime_nsec());
        let cached = ctime(&fs::metadata(&target).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        // A coarse clock may not have ticked since the cached write.
        while ctime(&fs::metadata(&target).unwrap()) == cached {
            assert!(Instant::now() < deadline, "ctime never advanced");
            fs::write(&target, "0riginal").unwrap();
            fs::File::options()
                .write(true)
                .open(&target)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }
        let after = poll_at(&roots, &instance, "a.txt", cacheable()).unwrap();
        assert_ne!(after.version, before.version);
    }

    #[test]
    fn stamps_inside_or_after_the_racy_window_are_not_trusted() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let stamp = |mtime: u64, ctime: u64| Stamp {
            dev: 1,
            ino: 1,
            len: 1,
            mtime_ns: i128::from(mtime) * 1_000_000_000,
            ctime_ns: i128::from(ctime) * 1_000_000_000,
            mode: 0o644,
        };
        for (mtime, ctime, racy) in [
            (990, 990, false),
            (990, 999, true),
            (999, 990, true),
            (1_005, 990, true),
        ] {
            assert_eq!(stamp(mtime, ctime).racy(now), racy, "{mtime} {ctime}");
        }
    }

    #[test]
    fn a_stale_save_version_conflicts_after_a_poll_cache_hit() {
        let (_dir, roots, instance) = fixture();
        let target = roots[0].join("a.txt");
        fs::write(&target, "original").unwrap();
        poll_at(&roots, &instance, "a.txt", cacheable()).unwrap();
        let stale = poll_at(&roots, &instance, "a.txt", cacheable())
            .unwrap()
            .version
            .unwrap();
        fs::write(&target, "agent update").unwrap();
        let error = save_file(&roots, &instance, request("a.txt", &stale, "browser")).unwrap_err();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert_eq!(fs::read_to_string(&target).unwrap(), "agent update");
    }

    #[test]
    fn container_inspection_is_cached_for_polls_and_fresh_for_saves() {
        use crate::containers::VolumeMount;
        use std::cell::Cell;
        use std::rc::Rc;

        struct ResetInspectHook;
        impl Drop for ResetInspectHook {
            fn drop(&mut self) {
                INSPECT_HOOK.set(None);
            }
        }
        let _reset = ResetInspectHook;
        let (_dir, roots, mut instance) = fixture();
        instance.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: Some("c1".into()),
            image: "alpine:latest".into(),
            container_name: "c".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let calls = Rc::new(Cell::new(0));
        let live_id = Rc::new(std::cell::RefCell::new(String::from("c1")));
        let (counted, id, root) = (calls.clone(), live_id.clone(), roots[0].clone());
        INSPECT_HOOK.set(Some(Box::new(move |_| {
            counted.set(counted.get() + 1);
            Some(InspectedContainer {
                id: id.borrow().clone(),
                running: true,
                runtime_handler: None,
                bind_mounts: vec![VolumeMount {
                    host_path: root.to_string_lossy().into_owned(),
                    container_path: "/workspace".into(),
                    read_only: false,
                }],
                ordinary_mounts: vec![],
                opaque_mounts: vec![],
            })
        })));
        let confined = project_file(&roots, FsPath::new("a.txt")).unwrap();
        let mut version = None;
        for _ in 0..3 {
            let poll =
                read_file_snapshot(&roots, &confined, Some(&instance), false, true, true).unwrap();
            assert!(poll.edit_disabled_reason.is_none());
            version = poll.version;
        }
        assert_eq!(calls.get(), 1, "polls share one inspection");
        let version = version.unwrap();
        save_file(&roots, &instance, request("a.txt", &version, "saved")).unwrap();
        assert_eq!(calls.get(), 2);
        let stale = save_file(&roots, &instance, request("a.txt", &version, "again")).unwrap_err();
        assert_eq!(stale.0, StatusCode::CONFLICT);
        assert_eq!(calls.get(), 3, "every save inspects fresh");
        *live_id.borrow_mut() = "replaced".into();
        let current = snapshot(&roots, &instance, "a.txt").version.unwrap();
        let blocked = save_file(&roots, &instance, request("a.txt", &current, "x")).unwrap_err();
        assert_eq!(blocked.0, StatusCode::FORBIDDEN);
        let poll =
            read_file_snapshot(&roots, &confined, Some(&instance), false, true, true).unwrap();
        assert!(poll.edit_disabled_reason.is_none(), "cached within the TTL");
        INSPECTS.lock().get_mut(&instance.id).unwrap().0 =
            Instant::now().checked_sub(INSPECT_TTL * 2).unwrap();
        let poll =
            read_file_snapshot(&roots, &confined, Some(&instance), false, true, true).unwrap();
        assert!(
            poll.edit_disabled_reason.is_some(),
            "expired entries re-inspect"
        );
        assert_eq!(fs::read_to_string(roots[0].join("a.txt")).unwrap(), "saved");
    }

    #[test]
    fn saves_existing_text_atomically_preserving_mode_and_exact_bytes() {
        let (_dir, roots, instance) = fixture();
        fs::create_dir(roots[0].join("sub")).unwrap();
        let target = roots[0].join("sub/script.sh");
        fs::write(&target, "#!/bin/sh\r\necho old\r\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o6751)).unwrap();
        let original = snapshot(&roots, &instance, "sub/script.sh");
        let before = snapshot(&roots, &instance, "sub/script.sh");
        assert_eq!(
            original.version, before.version,
            "reading must not change the version"
        );
        let content = "#!/bin/sh\r\necho new\r\n";
        save_file(
            &roots,
            &instance,
            request(
                "sub/script.sh",
                original.version.as_deref().unwrap(),
                content,
            ),
        )
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), content.as_bytes());
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o751
        );
        assert_ne!(
            snapshot(&roots, &instance, "sub/script.sh").version,
            original.version
        );
        assert_eq!(
            fs::read_dir(target.parent().unwrap()).unwrap().count(),
            1,
            "no staging files remain"
        );
    }

    #[test]
    fn refuses_stale_versions_replacements_deletions_and_read_only_files() {
        let (_dir, roots, instance) = fixture();
        let target = roots[0].join("a.txt");
        for action in ["edit", "replace", "delete", "permissions"] {
            fs::write(&target, "original").unwrap();
            let opened = snapshot(&roots, &instance, "a.txt");
            match action {
                "edit" => fs::write(&target, "agent update").unwrap(),
                "replace" => {
                    fs::remove_file(&target).unwrap();
                    fs::write(&target, "replacement").unwrap();
                }
                "delete" => fs::remove_file(&target).unwrap(),
                _ => fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap(),
            }
            let expected = fs::read(&target).ok();
            assert!(
                save_file(
                    &roots,
                    &instance,
                    request("a.txt", opened.version.as_deref().unwrap(), "user update")
                )
                .is_err(),
                "{action}"
            );
            assert_eq!(
                fs::read(&target).ok(),
                expected,
                "{action} must not be overwritten"
            );
            if target.exists() {
                fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
    }

    #[test]
    fn rejects_non_text_oversized_special_and_outside_paths() {
        let (_dir, roots, instance) = fixture();
        for (name, bytes) in [
            ("binary", vec![b'a', 0]),
            ("latin1", vec![0xff]),
            ("large", vec![b'a'; MAX_CONTENTS_BYTES + 1]),
        ] {
            fs::write(roots[0].join(name), bytes).unwrap();
            let opened = snapshot(&roots, &instance, name);
            assert!(opened.edit_disabled_reason.is_some(), "{name}");
            assert!(save_file(&roots, &instance, request(name, "anything", "update")).is_err());
        }
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        fs::write(&secret, "secret").unwrap();
        std::os::unix::fs::symlink(&secret, roots[0].join("escape")).unwrap();
        for path in ["../secret", "escape", secret.to_str().unwrap(), "missing"] {
            assert!(
                save_file(&roots, &instance, request(path, "anything", "overwrite")).is_err(),
                "{path}"
            );
        }
        assert_eq!(fs::read_to_string(secret).unwrap(), "secret");
        assert!(!roots[0].join("missing").exists());
        fs::create_dir(roots[0].join("folder")).unwrap();
        assert!(save_file(&roots, &instance, request("folder", "v", "overwrite")).is_err());
        nix::unistd::mkfifo(&roots[0].join("pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(save_file(&roots, &instance, request("pipe", "v", "overwrite")).is_err());
    }

    #[test]
    fn transcript_provenance_never_grants_write_access() {
        let (_dir, roots, instance) = fixture();
        let outside = tempfile::tempdir().unwrap();
        let path = outside.path().join("plan.md");
        fs::write(&path, "plan").unwrap();
        let confined = file_provenance::confine_path(
            &roots,
            || Ok([path.clone()].into_iter().collect()),
            &path,
        )
        .unwrap();
        let opened =
            read_file_snapshot(&roots, &confined, Some(&instance), false, true, false).unwrap();
        assert_eq!(
            opened.edit_disabled_reason.as_deref(),
            Some("Files outside the Session's project are read-only")
        );
        assert!(save_file(
            &roots,
            &instance,
            request(
                path.to_str().unwrap(),
                opened.version.as_deref().unwrap(),
                "overwrite"
            )
        )
        .is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "plan");
    }

    #[test]
    fn concurrent_dashboard_saves_accept_only_one_opened_version() {
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
        let barrier = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let jobs: Vec<_> = ["one", "two"]
                .into_iter()
                .map(|text| {
                    let (roots, instance, barrier, opened) = (&roots, &instance, &barrier, &opened);
                    scope.spawn(move || {
                        barrier.wait();
                        save_file(roots, instance, request("a.txt", opened, text))
                    })
                })
                .collect();
            jobs.into_iter()
                .map(|job| job.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(SaveError(StatusCode::CONFLICT, _))))
                .count(),
            1
        );
    }

    #[test]
    fn permission_and_size_failures_keep_the_original_and_remove_staging() {
        let (_dir, roots, instance) = fixture();
        let path = roots[0].join("a.txt");
        fs::write(&path, "original").unwrap();
        let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
        for content in [
            String::from("text\0binary"),
            "a".repeat(MAX_CONTENTS_BYTES + 1),
        ] {
            assert!(save_file(&roots, &instance, request("a.txt", &opened, &content)).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        }
        // Some write bit exists, but the owner has no write access.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o464)).unwrap();
        let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
        assert_eq!(
            save_file(&roots, &instance, request("a.txt", &opened, "overwrite"))
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
        fs::set_permissions(&roots[0], fs::Permissions::from_mode(0o555)).unwrap();
        let failed = save_file(&roots, &instance, request("a.txt", &opened, "overwrite"));
        fs::set_permissions(&roots[0], fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(failed.unwrap_err().0, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert_eq!(fs::read_dir(&roots[0]).unwrap().count(), 1);
    }

    #[test]
    fn version_only_reads_and_save_checks_never_probe_file_exchange() {
        use crate::session::anchored_fs::{
            FileExchangePhase, FILE_EXCHANGE_CHECKS, FILE_EXCHANGE_HOOK,
        };
        use std::cell::Cell;
        use std::rc::Rc;

        let _hooks = ResetExchangeHooks;
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let confined = project_file(&roots, FsPath::new("a.txt")).unwrap();
        let checks = FILE_EXCHANGE_CHECKS.get();
        crate::process::EXCHANGE_ERROR.set(Some(libc::EOPNOTSUPP));
        let poll =
            read_file_snapshot(&roots, &confined, Some(&instance), false, true, true).unwrap();
        assert!(poll.content.is_empty());
        assert!(poll.edit_disabled_reason.is_none());
        let opened = poll.version;
        assert_eq!(FILE_EXCHANGE_CHECKS.get(), checks);
        let reached_exchange = Rc::new(Cell::new(false));
        let observed = reached_exchange.clone();
        FILE_EXCHANGE_HOOK.set(Some(Box::new(move |phase, _, _| {
            if phase == FileExchangePhase::BeforeExchange {
                observed.set(true);
            }
        })));
        let error = save_file(
            &roots,
            &instance,
            request("a.txt", opened.as_deref().unwrap(), "browser"),
        )
        .unwrap_err();
        assert!(reached_exchange.get(), "both save checks must complete");
        assert_eq!(FILE_EXCHANGE_CHECKS.get(), checks);
        assert_eq!(error.0, StatusCode::FORBIDDEN);
        assert_eq!(error.1, EXCHANGE_UNSUPPORTED);
        assert_eq!(
            fs::read_to_string(roots[0].join("a.txt")).unwrap(),
            "original"
        );
        assert_eq!(fs::read_dir(&roots[0]).unwrap().count(), 1);
    }

    #[test]
    fn exchange_preserves_writers_across_validation_verification_and_undo() {
        use crate::session::anchored_fs::{FileExchangePhase as Phase, FILE_EXCHANGE_HOOK};
        use std::os::unix::fs::FileExt;
        for (case, expected, recovery) in [
            ("in-place before exchange", "external", None),
            ("rename before exchange", "external", None),
            ("recreate before exchange", "external", None),
            ("held writer after exchange", "external", None),
            ("third writer after exchange", "third", Some("original")),
            ("third writer before undo", "third", Some("external")),
            ("third writer during undo", "external", Some("third")),
            ("in-place writer during undo", "external", Some("third")),
            ("in-place writer after publication", "third", None),
        ] {
            let _hooks = ResetExchangeHooks;
            let (_dir, roots, instance) = fixture();
            let target = roots[0].join("a.txt");
            fs::write(&target, "original").unwrap();
            let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
            let modified = fs::metadata(&target).unwrap().modified().unwrap();
            let held = fs::OpenOptions::new().write(true).open(&target).unwrap();
            if case == "third writer after exchange" {
                fs::write(roots[0].join("a.txt.aoe-conflict"), "earlier conflict").unwrap();
            }
            FILE_EXCHANGE_HOOK.set(Some(Box::new(move |phase, target, _stage| {
                let replace = |text: &str| {
                    let temporary = target.with_extension("agent-stage");
                    fs::write(&temporary, text).unwrap();
                    fs::rename(temporary, target).unwrap();
                };
                if phase == Phase::BeforeExchange {
                    match case {
                        "in-place before exchange" => {
                            fs::write(target, "external").unwrap();
                            fs::File::options()
                                .write(true)
                                .open(target)
                                .unwrap()
                                .set_times(fs::FileTimes::new().set_modified(modified))
                                .unwrap();
                        }
                        "rename before exchange" => replace("external"),
                        "recreate before exchange" => {
                            fs::remove_file(target).unwrap();
                            fs::write(target, "external").unwrap();
                        }
                        "third writer before undo"
                        | "third writer during undo"
                        | "in-place writer during undo" => {
                            fs::write(target, "external").unwrap();
                        }
                        _ => {}
                    }
                }
                if phase == Phase::AfterExchange {
                    match case {
                        "held writer after exchange" => {
                            assert_eq!(held.write_at(b"external", 0).unwrap(), 8);
                        }
                        "third writer after exchange" => replace("third"),
                        "in-place writer during undo" | "in-place writer after publication" => {
                            fs::write(target, "third").unwrap();
                        }
                        _ => {}
                    }
                }
                if phase == Phase::BeforeUndo && case == "third writer before undo" {
                    replace("third");
                }
                if phase == Phase::UndoExchange && case == "third writer during undo" {
                    replace("third");
                }
            })));
            let result = save_file(&roots, &instance, request("a.txt", &opened, "browser"));
            FILE_EXCHANGE_HOOK.set(None);
            if case == "in-place writer after publication" {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().0, StatusCode::CONFLICT, "{case}");
            }
            assert_eq!(fs::read_to_string(&target).unwrap(), expected, "{case}");
            if let Some(recovery) = recovery {
                let suffix = if case == "third writer after exchange" {
                    ".1"
                } else {
                    ""
                };
                assert_eq!(
                    fs::read_to_string(roots[0].join(format!("a.txt.aoe-conflict{suffix}")))
                        .unwrap(),
                    recovery,
                    "{case}"
                );
                if !suffix.is_empty() {
                    assert_eq!(
                        fs::read_to_string(roots[0].join("a.txt.aoe-conflict")).unwrap(),
                        "earlier conflict"
                    );
                }
            } else {
                assert_eq!(
                    fs::read_dir(&roots[0]).unwrap().count(),
                    1,
                    "{case}: verified stages are removed"
                );
            }
        }
    }

    #[test]
    fn exchange_restores_special_entries_without_following_or_unlinking_them() {
        use crate::session::anchored_fs::{FileExchangePhase, FILE_EXCHANGE_HOOK};
        for kind in ["symlink", "directory", "fifo"] {
            let _hooks = ResetExchangeHooks;
            let (_dir, roots, instance) = fixture();
            let outside = tempfile::tempdir().unwrap();
            let secret = outside.path().join("secret");
            fs::write(&secret, "outside").unwrap();
            let target = roots[0].join("a.txt");
            fs::write(&target, "original").unwrap();
            let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
            let secret_for_hook = secret.clone();
            FILE_EXCHANGE_HOOK.set(Some(Box::new(move |phase, target, _| {
                if phase == FileExchangePhase::BeforeExchange {
                    fs::remove_file(target).unwrap();
                    match kind {
                        "symlink" => std::os::unix::fs::symlink(&secret_for_hook, target).unwrap(),
                        "directory" => fs::create_dir(target).unwrap(),
                        _ => nix::unistd::mkfifo(
                            target,
                            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
                        )
                        .unwrap(),
                    }
                }
            })));
            assert_eq!(
                save_file(&roots, &instance, request("a.txt", &opened, "browser"))
                    .unwrap_err()
                    .0,
                StatusCode::CONFLICT,
                "{kind}"
            );
            let metadata = fs::symlink_metadata(&target).unwrap();
            use std::os::unix::fs::FileTypeExt;
            match kind {
                "symlink" => assert!(metadata.is_symlink()),
                "directory" => assert!(metadata.is_dir()),
                _ => assert!(metadata.file_type().is_fifo()),
            }
            assert_eq!(fs::read_to_string(&secret).unwrap(), "outside");
            assert_eq!(fs::read_dir(&roots[0]).unwrap().count(), 1, "{kind}");
        }
    }

    #[test]
    fn failed_undo_preserves_the_displaced_version_and_reports_its_path() {
        use crate::session::anchored_fs::{FileExchangePhase, FILE_EXCHANGE_HOOK};
        let _hooks = ResetExchangeHooks;
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
        FILE_EXCHANGE_HOOK.set(Some(Box::new(|phase, target, _| {
            if phase == FileExchangePhase::BeforeExchange {
                fs::write(target, "external").unwrap();
            }
            if phase == FileExchangePhase::BeforeUndo {
                crate::process::EXCHANGE_ERROR.set(Some(libc::EIO));
            }
        })));
        let error = save_file(&roots, &instance, request("a.txt", &opened, "browser")).unwrap_err();
        assert_eq!(error.0, StatusCode::CONFLICT);
        let recovery = roots[0].join("a.txt.aoe-conflict");
        assert_eq!(fs::read_to_string(&recovery).unwrap(), "external");
        assert!(error.1.contains(recovery.to_str().unwrap()), "{}", error.1);
        assert!(
            error.1.contains(
                "The .aoe-copy-* alias can be deleted after inspecting the conflict file."
            ),
            "{}",
            error.1
        );
        assert_eq!(
            fs::read_to_string(roots[0].join("a.txt")).unwrap(),
            "browser"
        );
    }

    #[test]
    fn exhausted_recovery_names_never_remove_the_unverified_displaced_file() {
        use crate::session::anchored_fs::{FileExchangePhase, FILE_EXCHANGE_HOOK};
        let _hooks = ResetExchangeHooks;
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
        for n in 0..100 {
            let suffix = if n == 0 {
                String::new()
            } else {
                format!(".{n}")
            };
            fs::write(
                roots[0].join(format!("a.txt.aoe-conflict{suffix}")),
                "earlier",
            )
            .unwrap();
        }
        FILE_EXCHANGE_HOOK.set(Some(Box::new(|phase, target, _| {
            if phase == FileExchangePhase::AfterExchange {
                let other = target.with_extension("other");
                fs::write(&other, "third").unwrap();
                fs::rename(other, target).unwrap();
            }
        })));
        let error = save_file(&roots, &instance, request("a.txt", &opened, "browser")).unwrap_err();
        assert_eq!(error.0, StatusCode::INTERNAL_SERVER_ERROR);
        let staged = fs::read_dir(&roots[0])
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".aoe-copy-")
            })
            .unwrap();
        assert_eq!(fs::read_to_string(&staged).unwrap(), "original");
        assert!(error.1.contains(staged.to_str().unwrap()), "{}", error.1);
        assert_eq!(fs::read_to_string(roots[0].join("a.txt")).unwrap(), "third");
        assert_eq!(fs::read_dir(&roots[0]).unwrap().count(), 102);
    }

    #[test]
    fn cached_support_does_not_mask_publication_failures() {
        for errno in [
            libc::EINVAL,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
            libc::EXDEV,
            libc::EBUSY,
        ] {
            let _hooks = ResetExchangeHooks;
            let (_dir, roots, instance) = fixture();
            fs::write(roots[0].join("a.txt"), "original").unwrap();
            let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
            crate::process::EXCHANGE_ERROR.set(Some(errno));
            let cached = snapshot(&roots, &instance, "a.txt");
            assert!(cached.edit_disabled_reason.is_none());
            assert_eq!(cached.version.as_deref(), Some(opened.as_str()));
            let error =
                save_file(&roots, &instance, request("a.txt", &opened, "browser")).unwrap_err();
            if [libc::EXDEV, libc::EBUSY].contains(&errno) {
                assert_eq!(error.0, StatusCode::INTERNAL_SERVER_ERROR);
                assert!(
                    error
                        .1
                        .starts_with("File save failed: exchanging project file:"),
                    "{}",
                    error.1
                );
                assert!(!error.1.contains("check the file before retrying"));
            } else {
                assert_eq!(error.0, StatusCode::FORBIDDEN);
                assert_eq!(error.1, EXCHANGE_UNSUPPORTED);
            }
            assert_eq!(
                fs::read_to_string(roots[0].join("a.txt")).unwrap(),
                "original"
            );
            assert_eq!(fs::read_dir(&roots[0]).unwrap().count(), 1);
        }
    }

    #[test]
    fn an_exchange_that_becomes_unsupported_after_the_probe_never_falls_back() {
        use crate::session::anchored_fs::{FileExchangePhase, FILE_EXCHANGE_HOOK};
        let _hooks = ResetExchangeHooks;
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
        FILE_EXCHANGE_HOOK.set(Some(Box::new(|phase, _, _| {
            if phase == FileExchangePhase::BeforeExchange {
                crate::process::EXCHANGE_ERROR.set(Some(libc::EOPNOTSUPP));
            }
        })));
        let error = save_file(&roots, &instance, request("a.txt", &opened, "browser")).unwrap_err();
        assert_eq!(error.0, StatusCode::FORBIDDEN);
        assert_eq!(error.1, EXCHANGE_UNSUPPORTED);
        assert_eq!(
            fs::read_to_string(roots[0].join("a.txt")).unwrap(),
            "original"
        );
        assert_eq!(fs::read_dir(&roots[0]).unwrap().count(), 1);
    }

    #[test]
    fn a_rejected_draft_stage_never_receives_public_permissions() {
        use crate::session::anchored_fs::{FileExchangePhase, FILE_EXCHANGE_HOOK};
        let _hooks = ResetExchangeHooks;
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        fs::set_permissions(roots[0].join("a.txt"), fs::Permissions::from_mode(0o644)).unwrap();
        let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
        FILE_EXCHANGE_HOOK.set(Some(Box::new(|phase, target, stage| {
            if phase == FileExchangePhase::Staged {
                assert_eq!(
                    fs::metadata(stage).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                fs::write(target, "external").unwrap();
            }
        })));
        let error = save_file(
            &roots,
            &instance,
            request("a.txt", &opened, "private draft"),
        )
        .unwrap_err();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert_eq!(
            fs::read_to_string(roots[0].join("a.txt")).unwrap(),
            "external"
        );
        assert_eq!(fs::read_dir(&roots[0]).unwrap().count(), 1);
    }

    #[test]
    fn sync_failure_after_publication_reports_uncertainty_without_a_false_conflict() {
        use crate::session::anchored_fs::{FileExchangePhase, FAIL_SYNC_ONCE, FILE_EXCHANGE_HOOK};
        let _hooks = ResetExchangeHooks;
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let opened = snapshot(&roots, &instance, "a.txt").version.unwrap();
        FILE_EXCHANGE_HOOK.set(Some(Box::new(|phase, target, _| {
            if phase == FileExchangePhase::AfterExchange {
                FAIL_SYNC_ONCE.set(Some(target.parent().unwrap().to_path_buf()));
            }
        })));
        let error = save_file(&roots, &instance, request("a.txt", &opened, "browser")).unwrap_err();
        assert_eq!(error.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            error
                .1
                .contains("file was saved, but directory sync failed"),
            "{}",
            error.1
        );
        assert!(!error.1.contains("File changed on disk"));
        assert_eq!(
            fs::read_to_string(roots[0].join("a.txt")).unwrap(),
            "browser"
        );
    }

    #[test]
    fn inspected_sandbox_mounts_distinguish_shared_and_separate_copies() {
        use crate::containers::container_interface::{InspectedContainer, InspectedMount};
        use crate::containers::VolumeMount;
        let (_dir, roots, _instance) = fixture();
        let path = roots[0].join("a.txt");
        fs::write(&path, "a").unwrap();
        let mut container = InspectedContainer {
            id: "container".into(),
            running: true,
            runtime_handler: None,
            bind_mounts: vec![VolumeMount {
                host_path: roots[0].to_string_lossy().into_owned(),
                container_path: "/workspace".into(),
                read_only: false,
            }],
            ordinary_mounts: vec![],
            opaque_mounts: vec![],
        };
        assert_eq!(sandbox_mount_reason(&container, &path), None);
        container.bind_mounts[0].read_only = true;
        assert_eq!(
            sandbox_mount_reason(&container, &path),
            Some("The Sandbox mounts this folder read-only")
        );
        container.bind_mounts[0].read_only = false;
        for opaque in [false, true] {
            let mount = InspectedMount {
                kind: "volume".into(),
                name: None,
                source: None,
                container_path: "/workspace".into(),
                read_only: false,
            };
            if opaque {
                container.opaque_mounts.push(mount);
            } else {
                container.ordinary_mounts.push(mount);
            }
            assert_eq!(
                sandbox_mount_reason(&container, &path),
                Some("The Sandbox uses a separate volume for this folder")
            );
            container.ordinary_mounts.clear();
            container.opaque_mounts.clear();
        }
        container.bind_mounts.push(VolumeMount {
            host_path: path.to_string_lossy().into_owned(),
            container_path: "/workspace/a.txt".into(),
            read_only: false,
        });
        assert_eq!(
            sandbox_mount_reason(&container, &path),
            Some("This file is mounted separately in the Sandbox")
        );
    }

    #[test]
    fn cancelled_handler_keeps_instance_locked_until_the_save_finishes() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;
        use std::time::Duration;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_dir, roots, instance) = fixture();
            let target = roots[0].join("a.txt");
            fs::write(&target, "original").unwrap();
            let opened = snapshot(&roots, &instance, "a.txt");
            let state = crate::server::test_support::build_test_app_state(vec![instance.clone()]);
            let lock = state.instance_lock(&instance.id).await;
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            // Queue the save so cancellation cannot race its completion.
            let blocker = tokio::task::spawn_blocking(move || {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            started_rx.await.unwrap();
            let mut handler = Box::pin(save_session_file(
                State(state),
                Path(instance.id),
                Ok(Json(request(
                    "a.txt",
                    opened.version.as_deref().unwrap(),
                    "updated",
                ))),
            ));
            poll_fn(|cx| {
                assert!(handler.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            assert!(lock.try_lock().is_err());
            drop(handler);
            assert!(
                lock.try_lock().is_err(),
                "cancelled request released the save lock"
            );
            assert_eq!(fs::read_to_string(&target).unwrap(), "original");
            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            let _guard = tokio::time::timeout(Duration::from_secs(10), lock.lock())
                .await
                .unwrap();
            assert_eq!(fs::read_to_string(&target).unwrap(), "updated");
        });
    }

    #[tokio::test]
    async fn router_round_trips_versions_and_existing_text() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let state = crate::server::test_support::build_test_app_state(vec![instance.clone()]);
        let router =
            crate::server::test_support::build_router_for_test(state).layer(axum::Extension(
                axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))),
            ));
        let endpoint = format!("/api/sessions/{}/file", instance.id);
        let get = || {
            Request::builder()
                .header("host", "127.0.0.1")
                .uri(format!("{endpoint}?path=a.txt&editing=true"))
                .body(Body::empty())
                .unwrap()
        };
        let response = router.clone().oneshot(get()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let opened: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 10_000).await.unwrap()).unwrap();
        let put = || {
            Request::builder().header("host", "127.0.0.1").method("PUT").uri(&endpoint).header("content-type", "application/json")
            .body(Body::from(serde_json::json!({"path":"a.txt", "version":opened["version"], "content":"updated\n"}).to_string())).unwrap()
        };
        assert_eq!(
            router.clone().oneshot(put()).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            router.clone().oneshot(put()).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            fs::read_to_string(roots[0].join("a.txt")).unwrap(),
            "updated\n"
        );
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .header("host", "127.0.0.1")
                    .uri(format!("{endpoint}?path=a.txt&version_only=true"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let current: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 10_000).await.unwrap()).unwrap();
        assert_eq!(current["content"], "");
        assert_ne!(current["version"], opened["version"]);
        let content = "x".repeat(1_100_000);
        let response = router.oneshot(Request::builder().header("host", "127.0.0.1").method("PUT").uri(&endpoint)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::json!({"path":"a.txt", "version":current["version"], "content":content}).to_string())).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(fs::read_to_string(roots[0].join("a.txt")).unwrap(), content);
    }

    #[tokio::test]
    async fn router_denies_cityhall_before_malformed_bodies() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let (_dir, roots, instance) = fixture();
        fs::write(roots[0].join("a.txt"), "original").unwrap();
        let state =
            crate::server::test_support::build_test_app_state_cityhall(vec![instance.clone()]);
        let router =
            crate::server::test_support::build_router_for_test(state).layer(axum::Extension(
                axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))),
            ));
        let response = router
            .oneshot(
                Request::builder()
                    .header("host", "127.0.0.1")
                    .method("PUT")
                    .uri(format!("/api/sessions/{}/file", instance.id))
                    .header("content-type", "application/json")
                    .body(Body::from("not json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(response.into_body(), 10_000)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"], "cityhall_mode");
        assert_eq!(
            fs::read_to_string(roots[0].join("a.txt")).unwrap(),
            "original"
        );
    }
}
