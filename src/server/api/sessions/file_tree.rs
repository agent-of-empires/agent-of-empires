//! The dashboard's project tree: list one folder, create, move or delete entries.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::extract::{rejection::JsonRejection, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use cap_std::fs::{Dir, Metadata, OpenOptions};
use serde::{Deserialize, Serialize};

use super::diff::SessionFileScope;
use super::file_edit::{sandbox_reason, SAVES};
use crate::server::api::file_provenance::{confine_path, Confined};
use crate::server::api::{
    api_error, cityhall_block, find_instance, read_only_block, session_not_found,
};
use crate::server::AppState;
use crate::session::{AnchoredDir, Instance};

const MAX_ENTRIES: usize = 5000;
type TreeError = (StatusCode, &'static str);

#[derive(Deserialize)]
pub struct TreePathQuery {
    #[serde(default)]
    pub path: String,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Dir,
    File,
    Symlink,
}

#[derive(Serialize)]
pub struct TreeEntry {
    name: String,
    kind: EntryKind,
}

#[derive(Serialize)]
pub struct TreeListing {
    entries: Vec<TreeEntry>,
    truncated: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NewEntryKind {
    File,
    Dir,
}

#[derive(Deserialize)]
pub struct CreateEntryRequest {
    pub path: String,
    pub kind: NewEntryKind,
}

#[derive(Deserialize)]
pub struct MoveEntryRequest {
    pub from: String,
    pub to: String,
}

fn io_error(error: std::io::Error) -> TreeError {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::PermissionDenied => (StatusCode::FORBIDDEN, "Permission denied"),
        ErrorKind::NotFound => (StatusCode::NOT_FOUND, "File or folder not found"),
        ErrorKind::AlreadyExists => (
            StatusCode::CONFLICT,
            "A file or folder with that name already exists",
        ),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "File operation failed"),
    }
}

/// Tree paths are relative to the session root and never climb out of it.
fn relative(path: &str) -> Result<&FsPath, TreeError> {
    let path = FsPath::new(path);
    if path.components().all(|c| matches!(c, Component::Normal(_))) {
        Ok(path)
    } else {
        Err((StatusCode::BAD_REQUEST, "Path must stay inside the project"))
    }
}

/// A folder opened beneath its session root without following a symlink at
/// any component, so the handle is the folder its path named when opened.
struct Folder {
    dir: Dir,
    canonical: PathBuf,
    identity: Identity,
}

type Identity = (u64, u64);

fn path_identity(path: &FsPath) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

/// Compared ignoring ASCII case, because macOS volumes usually do.
fn is_git_name(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().eq_ignore_ascii_case(b".git")
}

/// `roots` must be canonical. No provenance fallback: the tree only reaches
/// what lies under a session root.
fn open_folder(roots: &[PathBuf], path: &FsPath) -> Result<Folder, TreeError> {
    let first = roots
        .first()
        .ok_or((StatusCode::NOT_FOUND, "Project directory is unavailable"))?;
    let confined = if path.as_os_str().is_empty() {
        Confined {
            canonical: first.clone(),
            root: first.clone(),
        }
    } else {
        confine_path(roots, Default::default, path)?
    };
    if !confined.canonical.is_dir() {
        return Err((StatusCode::BAD_REQUEST, "Not a folder"));
    }
    let inner = confined
        .canonical
        .strip_prefix(&confined.root)
        .map_err(|_| (StatusCode::FORBIDDEN, "Path escapes project"))?;
    let unavailable = |_| {
        (
            StatusCode::CONFLICT,
            "The folder changed on disk; try again",
        )
    };
    let anchored = AnchoredDir::open(&confined.root).map_err(unavailable)?;
    let anchored = if inner.as_os_str().is_empty() {
        anchored
    } else {
        anchored.child(inner).map_err(unavailable)?
    };
    let file = std::fs::File::from(
        anchored
            .descriptor()
            .try_clone_to_owned()
            .map_err(io_error)?,
    );
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().map_err(io_error)?;
    Ok(Folder {
        dir: Dir::from_std_file(file),
        canonical: confined.canonical,
        identity: (meta.dev(), meta.ino()),
    })
}

/// What the tree never changes, found once per request.
struct Protected {
    roots: Vec<PathBuf>,
    /// Session roots and the folders holding them.
    root_holders: HashSet<Identity>,
    /// Each repository's git dirs: its own admin dir and the shared one.
    git_dirs: HashSet<Identity>,
    /// Git dirs and the folders holding them.
    git_holders: HashSet<Identity>,
}

impl Protected {
    /// `roots` must be canonical.
    fn new(roots: &[PathBuf]) -> Self {
        let project = roots.first().cloned().unwrap_or_default();
        let holders = |path: &FsPath| {
            path.ancestors()
                .take_while(|dir| dir.starts_with(&project))
                .filter_map(path_identity)
                .collect::<Vec<_>>()
        };
        let mut protected = Self {
            roots: roots.to_vec(),
            root_holders: HashSet::new(),
            git_dirs: HashSet::new(),
            git_holders: HashSet::new(),
        };
        for root in roots {
            protected.root_holders.extend(holders(root));
            let Ok(repo) = crate::git::open_repo_at(root) else {
                continue;
            };
            for dir in [repo.path(), repo.commondir()] {
                let Ok(dir) = dir.canonicalize() else {
                    continue;
                };
                protected.git_dirs.extend(path_identity(&dir));
                protected.git_holders.extend(holders(&dir));
            }
        }
        protected
    }

    /// Opens `path` and refuses it when changing it could reach git data or a session root.
    fn entry(&self, path: &str) -> Result<Entry, TreeError> {
        const GIT: TreeError = (
            StatusCode::FORBIDDEN,
            "Cannot change a repository's git data",
        );
        let path = relative(path)?;
        // Deleting a main checkout's `.git` would take every linked worktree with it.
        if path.components().any(|c| is_git_name(c.as_os_str())) {
            return Err(GIT);
        }
        let leaf = path
            .file_name()
            .ok_or((StatusCode::BAD_REQUEST, "Choose a file or folder name"))?
            .to_owned();
        let folder = open_folder(&self.roots, path.parent().unwrap_or(FsPath::new("")))?;
        // The resolved folder, so a symlink or another spelling cannot alias a git dir.
        let project = self.roots.first().cloned().unwrap_or_default();
        let in_git = folder
            .canonical
            .ancestors()
            .take_while(|dir| dir.starts_with(&project))
            .any(|dir| {
                dir.file_name().is_some_and(is_git_name)
                    || path_identity(dir).is_some_and(|id| self.git_dirs.contains(&id))
            });
        if in_git {
            return Err(GIT);
        }
        let entry = Entry { folder, leaf };
        let Ok(meta) = entry.metadata() else {
            return Ok(entry);
        };
        if meta.file_type().is_symlink() {
            // Changing a link leaves its target alone.
            return Ok(entry);
        }
        use cap_std::fs::MetadataExt;
        let id = (meta.dev(), meta.ino());
        // Compared by identity, so `REPO` on a case-insensitive volume is still `repo`.
        if self.root_holders.contains(&id) {
            return Err((StatusCode::FORBIDDEN, "Cannot change a session root folder"));
        }
        if self.git_holders.contains(&id) {
            return Err(GIT);
        }
        // A nested clone, or another session's worktree inside the project.
        if meta.is_dir() && holds_git(&entry.folder.dir, &entry.leaf).map_err(io_error)? {
            return Err((StatusCode::FORBIDDEN, "This folder holds a git repository"));
        }
        Ok(entry)
    }

    /// Opens `path` again under `SAVES` and checks it still names the folder the checks approved.
    fn recheck(&self, path: &str, approved: &Entry) -> Result<Entry, TreeError> {
        let entry = self.entry(path)?;
        if entry.folder.identity != approved.folder.identity
            || entry.folder.canonical != approved.folder.canonical
        {
            return Err((
                StatusCode::CONFLICT,
                "The folder changed on disk; try again",
            ));
        }
        Ok(entry)
    }
}

/// Whether the folder `name` in `dir` has a `.git` file or folder anywhere below it.
fn holds_git(dir: &Dir, name: &std::ffi::OsStr) -> std::io::Result<bool> {
    use cap_std::fs::OpenOptionsExt;
    let dir = Dir::from_std_file(
        dir.open_with(
            name,
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY),
        )?
        .into_std(),
    );
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        if is_git_name(&name) {
            return Ok(true);
        }
        let kind = match entry.file_type() {
            Ok(kind) if !kind.is_dir() && !kind.is_file() && !kind.is_symlink() => {
                dir.symlink_metadata(&name)?.file_type()
            }
            kind => kind?,
        };
        if kind.is_dir() && holds_git(&dir, &name)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One named entry in an opened folder. It may not exist yet.
struct Entry {
    folder: Folder,
    leaf: OsString,
}

impl Entry {
    fn path(&self) -> PathBuf {
        self.folder.canonical.join(&self.leaf)
    }

    fn metadata(&self) -> Result<Metadata, TreeError> {
        self.folder
            .dir
            .symlink_metadata(&self.leaf)
            .map_err(io_error)
    }

    fn fd(&self) -> Result<OwnedFd, TreeError> {
        self.folder
            .dir
            .as_fd()
            .try_clone_to_owned()
            .map_err(io_error)
    }

    /// An existing file or folder must itself be shared with the Sandbox; a new
    /// name or a symlink only needs its folder to be, and nothing mounted at the name.
    fn sandbox_check(
        &self,
        instance: &Instance,
        existing: Option<&Metadata>,
    ) -> Result<(), TreeError> {
        let reason = match existing {
            Some(meta) if !meta.file_type().is_symlink() => {
                sandbox_reason(instance, &self.path(), false, None)
            }
            _ => sandbox_reason(instance, &self.folder.canonical, false, Some(&self.leaf)),
        };
        reason.map_or(Ok(()), |reason| Err((StatusCode::FORBIDDEN, reason)))
    }
}

fn canonical_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots.iter().filter_map(|p| p.canonicalize().ok()).collect()
}

fn list(roots: &[PathBuf], path: &str) -> Result<TreeListing, TreeError> {
    let folder = open_folder(roots, relative(path)?)?;
    let mut entries = Vec::new();
    for entry in folder.dir.entries().map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        // A lossy name could address a different entry, so leave it out.
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let mut kind = entry.file_type();
        // Some filesystems report no type in the listing.
        if kind
            .as_ref()
            .is_ok_and(|k| !k.is_dir() && !k.is_file() && !k.is_symlink())
        {
            kind = folder.dir.symlink_metadata(&name).map(|m| m.file_type());
        }
        let kind = match kind {
            Ok(kind) if kind.is_dir() => EntryKind::Dir,
            Ok(kind) if kind.is_symlink() => EntryKind::Symlink,
            Ok(_) => EntryKind::File,
            // Removed since the folder was read.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error(error)),
        };
        entries.push(TreeEntry { name, kind });
    }
    entries.sort_by(|a, b| {
        (a.kind != EntryKind::Dir)
            .cmp(&(b.kind != EntryKind::Dir))
            .then_with(|| a.name.cmp(&b.name))
    });
    let truncated = entries.len() > MAX_ENTRIES;
    entries.truncate(MAX_ENTRIES);
    Ok(TreeListing { entries, truncated })
}

fn create(
    roots: &[PathBuf],
    instance: &Instance,
    request: &CreateEntryRequest,
) -> Result<(), TreeError> {
    let protected = Protected::new(roots);
    let entry = protected.entry(&request.path)?;
    entry.sandbox_check(instance, None)?;
    let _save = SAVES.lock();
    let entry = protected.recheck(&request.path, &entry)?;
    let dir = &entry.folder.dir;
    match request.kind {
        NewEntryKind::File => dir
            .open_with(&entry.leaf, OpenOptions::new().write(true).create_new(true))
            .map(drop),
        NewEntryKind::Dir => dir.create_dir(&entry.leaf),
    }
    .map_err(io_error)
}

fn move_entry(
    roots: &[PathBuf],
    instance: &Instance,
    request: &MoveEntryRequest,
) -> Result<(), TreeError> {
    let protected = Protected::new(roots);
    let from = protected.entry(&request.from)?;
    let to = protected.entry(&request.to)?;
    let meta = from.metadata()?;
    if meta.is_dir() && to.path().starts_with(from.path()) {
        return Err((StatusCode::BAD_REQUEST, "Cannot move a folder into itself"));
    }
    from.sandbox_check(instance, Some(&meta))?;
    to.sandbox_check(instance, None)?;
    let _save = SAVES.lock();
    let from = protected.recheck(&request.from, &from)?;
    let to = protected.recheck(&request.to, &to)?;
    // Never replaces an existing target, with no check-then-rename race.
    crate::process::rename_exclusive(&from.fd()?, &from.leaf, &to.fd()?, &to.leaf).map_err(io_error)
}

fn delete(roots: &[PathBuf], instance: &Instance, path: &str) -> Result<(), TreeError> {
    let protected = Protected::new(roots);
    let entry = protected.entry(path)?;
    entry.sandbox_check(instance, Some(&entry.metadata()?))?;
    let _save = SAVES.lock();
    let entry = protected.recheck(path, &entry)?;
    let dir = &entry.folder.dir;
    if entry.metadata()?.is_dir() {
        dir.remove_dir_all(&entry.leaf)
    } else {
        dir.remove_file(&entry.leaf)
    }
    .map_err(io_error)
}

pub async fn list_session_dir(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<TreePathQuery>,
) -> Response {
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let scope = match SessionFileScope::of(&state, &id).await {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || list(&canonical_roots(&scope.roots), &query.path))
        .await
    {
        Ok(Ok(listing)) => Json(listing).into_response(),
        Ok(Err((status, message))) => api_error(status, "file_tree", message),
        Err(error) => panicked(error),
    }
}

/// Shared by the write routes: refusals, the instance lock that keeps one
/// Sandbox for the whole operation, and blocking I/O off the runtime.
async fn write(
    state: Arc<AppState>,
    id: String,
    success: StatusCode,
    op: impl FnOnce(&[PathBuf], &Instance) -> Result<(), TreeError> + Send + 'static,
) -> Response {
    if let Some(response) = read_only_block(&state).or_else(|| cityhall_block(&state)) {
        return response;
    }
    let guard = state.instance_lock(&id).await.lock_owned().await;
    // Read under the lock, so a repo attached meanwhile is protected too.
    let scope = match SessionFileScope::of(&state, &id).await {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    match tokio::task::spawn_blocking(move || {
        let _guard = guard;
        op(&canonical_roots(&scope.roots), &instance)
    })
    .await
    {
        Ok(Ok(())) => success.into_response(),
        Ok(Err((status, message))) => api_error(status, "file_tree", message),
        Err(error) => panicked(error),
    }
}

fn panicked(error: tokio::task::JoinError) -> Response {
    tracing::error!(target: "http.api.sessions", %error, "file tree operation panicked");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "File operation failed",
    )
}

pub async fn create_session_entry(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<CreateEntryRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    write(state, id, StatusCode::CREATED, move |roots, instance| {
        create(roots, instance, &request)
    })
    .await
}

pub async fn move_session_entry(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<MoveEntryRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    write(state, id, StatusCode::NO_CONTENT, move |roots, instance| {
        move_entry(roots, instance, &request)
    })
    .await
}

pub async fn delete_session_entry(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<TreePathQuery>,
) -> Response {
    write(state, id, StatusCode::NO_CONTENT, move |roots, instance| {
        delete(roots, instance, &query.path)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> (tempfile::TempDir, Vec<PathBuf>, Instance) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let instance = Instance::new("tree", root.to_str().unwrap());
        (dir, vec![root], instance)
    }

    fn names(roots: &[PathBuf], path: &str) -> Vec<(String, EntryKind)> {
        let listing = list(roots, path).unwrap();
        listing
            .entries
            .into_iter()
            .map(|e| (e.name, e.kind))
            .collect()
    }

    #[test]
    fn creates_lists_moves_and_deletes_entries() {
        let (_dir, roots, inst) = fixture();
        let new = |path: &str, kind| CreateEntryRequest {
            path: path.into(),
            kind,
        };
        create(&roots, &inst, &new("src", NewEntryKind::Dir)).unwrap();
        create(&roots, &inst, &new("src/main.rs", NewEntryKind::File)).unwrap();
        create(&roots, &inst, &new(".env", NewEntryKind::File)).unwrap();
        assert_eq!(
            names(&roots, ""),
            [
                (String::from("src"), EntryKind::Dir),
                (String::from(".env"), EntryKind::File)
            ]
        );

        let mv = MoveEntryRequest {
            from: ".env".into(),
            to: "src/.env".into(),
        };
        move_entry(&roots, &inst, &mv).unwrap();
        assert_eq!(names(&roots, "src").len(), 2);

        delete(&roots, &inst, "src").unwrap();
        assert!(names(&roots, "").is_empty());
    }

    #[test]
    fn refuses_escapes_roots_overwrites_and_self_moves() {
        let (_dir, roots, inst) = fixture();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), roots[0].join("out")).unwrap();
        fs::create_dir_all(roots[0].join("repo/sub")).unwrap();
        fs::write(roots[0].join("a"), "a").unwrap();
        fs::write(roots[0].join("b"), "b").unwrap();
        let workspace = [roots[0].clone(), roots[0].join("repo")];
        let new = |path: &str| CreateEntryRequest {
            path: path.into(),
            kind: NewEntryKind::File,
        };
        let mv = |from: &str, to: &str| MoveEntryRequest {
            from: from.into(),
            to: to.into(),
        };

        fs::create_dir_all(roots[0].join(".git/objects")).unwrap();
        std::os::unix::fs::symlink(roots[0].join(".git"), roots[0].join("git-alias")).unwrap();
        // A `.bare` layout, another session's worktree, and a nested clone.
        let bare = [roots[0].join("bare")];
        git2::Repository::init_bare(bare[0].join(".bare")).unwrap();
        fs::write(bare[0].join(".git"), "gitdir: ./.bare\n").unwrap();
        fs::create_dir(roots[0].join("wt")).unwrap();
        fs::write(roots[0].join("wt/.git"), "gitdir: /elsewhere\n").unwrap();
        fs::create_dir_all(roots[0].join("vendor/lib/.git")).unwrap();

        let cases: [(&str, Result<(), TreeError>, StatusCode); 14] = [
            (
                "parent dir",
                create(&roots, &inst, &new("../x")),
                StatusCode::BAD_REQUEST,
            ),
            (
                "symlinked folder",
                create(&roots, &inst, &new("out/x")),
                StatusCode::FORBIDDEN,
            ),
            (
                "session root",
                delete(&roots, &inst, ""),
                StatusCode::BAD_REQUEST,
            ),
            (
                "workspace repo",
                delete(&workspace, &inst, "repo"),
                StatusCode::FORBIDDEN,
            ),
            (
                "existing target",
                move_entry(&roots, &inst, &mv("a", "b")),
                StatusCode::CONFLICT,
            ),
            (
                "delete .git",
                delete(&roots, &inst, ".git"),
                StatusCode::FORBIDDEN,
            ),
            (
                "delete .GIT",
                delete(&roots, &inst, ".GIT"),
                StatusCode::FORBIDDEN,
            ),
            (
                "delete .bare",
                delete(&bare, &inst, ".bare"),
                StatusCode::FORBIDDEN,
            ),
            (
                "delete a worktree",
                delete(&roots, &inst, "wt"),
                StatusCode::FORBIDDEN,
            ),
            (
                "move a worktree",
                move_entry(&roots, &inst, &mv("wt", "wt2")),
                StatusCode::FORBIDDEN,
            ),
            (
                "delete a folder holding a clone",
                delete(&roots, &inst, "vendor"),
                StatusCode::FORBIDDEN,
            ),
            (
                "delete through a .git alias",
                delete(&roots, &inst, "git-alias/objects"),
                StatusCode::FORBIDDEN,
            ),
            (
                "move into .git",
                move_entry(&roots, &inst, &mv("a", ".git/a")),
                StatusCode::FORBIDDEN,
            ),
            (
                "into itself",
                move_entry(&roots, &inst, &mv("repo", "repo/sub/x")),
                StatusCode::BAD_REQUEST,
            ),
        ];
        for (name, result, status) in cases {
            assert_eq!(result.unwrap_err().0, status, "{name}");
        }
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
        assert_eq!(fs::read_to_string(roots[0].join("b")).unwrap(), "b");
        assert!(roots[0].join(".git/objects").is_dir());
        assert!(bare[0].join(".bare").is_dir() && roots[0].join("vendor/lib/.git").is_dir());
    }
}
