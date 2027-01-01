//! `create_worktree`: fetching the base, resolving the branch, checkout and
//! submodule initialisation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use regex::Regex;

use super::branch::DefaultBranchInfo;
use super::{path_str, GitWorktree, FETCH_REMOTE};
use crate::git::error::{GitError, Result};
use crate::git::open_repo_at;
use crate::git::submodule_provenance::Initialization;
use crate::session::path_identity::canonicalize_or_raw;

#[derive(Clone, Copy)]
enum BranchMode {
    Reuse,
    Create,
    Attach { create_branch: bool, reserved: bool },
}

/// Redacts the userinfo of `scheme://user:token@host` URLs, which git echoes
/// in fetch errors, before stderr is logged or shown.
fn sanitize_remote_credentials(s: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"([a-zA-Z][a-zA-Z0-9+\-.]*://)[^/\s@]+@").expect("static regex always compiles")
    });
    re.replace_all(s, "${1}<redacted>@").into_owned()
}

/// A branch checked out elsewhere becomes `BranchAlreadyCheckedOut` (dropping
/// the other worktree's path); anything else keeps its redacted output.
fn classify_worktree_add_failure(combined: &str, branch: &str) -> GitError {
    let lower = combined.to_ascii_lowercase();
    if lower.contains("already used by worktree") || lower.contains("already checked out at") {
        GitError::BranchAlreadyCheckedOut(branch.to_string())
    } else {
        GitError::WorktreeCommandFailed(sanitize_remote_credentials(combined))
    }
}

/// Result of [`GitWorktree::fetch_branch`]. Non-`Ok` outcomes carry a detail
/// that callers surface as a stale-base warning.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FetchOutcome {
    Ok,
    Failed(String),
    Skipped(String),
    TimedOut,
}

type FetchKey = (PathBuf, String, String);

/// One slot per key; each variant carries when its fetch started.
enum FetchSlot {
    InFlight(Instant, Arc<FetchFlight>),
    Done(Instant, FetchOutcome),
}

impl FetchSlot {
    fn started(&self) -> Instant {
        match self {
            FetchSlot::InFlight(started, _) | FetchSlot::Done(started, _) => *started,
        }
    }
}

struct FetchFlight {
    outcome: Mutex<Option<FetchOutcome>>,
    ready: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The lock for one repo's shared `.git`. `git worktree add` and `git submodule
/// init` write it, and git fails with `could not lock config file` instead of
/// waiting, so concurrent creates in one repo take turns. Never held across a
/// fetch or a clone.
fn repo_lock(repo: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let key = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut locks = lock(LOCKS.get_or_init(Default::default));
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    locks.entry(key).or_default().clone()
}

/// Publishes the leader's outcome and wakes followers, also when the leader unwinds.
struct FlightLeader<'a> {
    slots: &'a Mutex<HashMap<FetchKey, FetchSlot>>,
    key: FetchKey,
    started: Instant,
    flight: Arc<FetchFlight>,
    outcome: Option<FetchOutcome>,
}

impl Drop for FlightLeader<'_> {
    fn drop(&mut self) {
        let outcome = self
            .outcome
            .take()
            .unwrap_or_else(|| FetchOutcome::Failed("git fetch aborted".to_string()));
        let mut slots = lock(self.slots);
        match outcome {
            FetchOutcome::Ok => {
                if slots
                    .get(&self.key)
                    .is_none_or(|slot| slot.started() <= self.started)
                {
                    slots.insert(
                        self.key.clone(),
                        FetchSlot::Done(self.started, outcome.clone()),
                    );
                }
            }
            _ => {
                if matches!(slots.get(&self.key),
                    Some(FetchSlot::InFlight(_, flight)) if Arc::ptr_eq(flight, &self.flight))
                {
                    slots.remove(&self.key);
                }
            }
        }
        drop(slots);
        *lock(&self.flight.outcome) = Some(outcome);
        self.flight.ready.notify_all();
    }
}

/// Runs `fetch` once per key across concurrent callers. A caller takes the outcome of
/// a fetch in flight, or a successful finished one, only if it started at or after
/// `requested`; otherwise it runs its own.
fn single_flight_fetch(
    slots: &Mutex<HashMap<FetchKey, FetchSlot>>,
    key: FetchKey,
    requested: Instant,
    fetch: impl FnOnce() -> FetchOutcome,
) -> FetchOutcome {
    let mut guard = lock(slots);
    match guard.get(&key) {
        Some(FetchSlot::Done(started, outcome)) if *started >= requested => return outcome.clone(),
        Some(FetchSlot::InFlight(started, flight)) if *started >= requested => {
            let flight = Arc::clone(flight);
            drop(guard);
            let mut outcome = lock(&flight.outcome);
            while outcome.is_none() {
                outcome = flight
                    .ready
                    .wait(outcome)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            return outcome.clone().expect("loop exits once set");
        }
        _ => {}
    }
    let flight = Arc::new(FetchFlight {
        outcome: Mutex::new(None),
        ready: Condvar::new(),
    });
    let started = Instant::now();
    guard.insert(
        key.clone(),
        FetchSlot::InFlight(started, Arc::clone(&flight)),
    );
    drop(guard);
    let mut leader = FlightLeader {
        slots,
        key,
        started,
        flight,
        outcome: None,
    };
    let outcome = fetch();
    leader.outcome = Some(outcome.clone());
    outcome
}

impl GitWorktree {
    /// `git fetch <remote> <branch>` with stdin nulled (no passphrase prompts)
    /// and a 10 second bound.
    fn fetch_branch(&self, remote: &str, branch: &str) -> FetchOutcome {
        let timeout = std::time::Duration::from_secs(10);
        let start = Instant::now();
        let result = match crate::git::command::hardened_git_within(Some(start + timeout)) {
            Some(mut cmd) => {
                cmd.args(["fetch", remote, branch])
                    .current_dir(&self.repo_path)
                    .stdin(std::process::Stdio::null());
                let remaining = timeout.saturating_sub(start.elapsed());
                crate::process::run_with_timeout_keeping_tail(&mut cmd, remaining)
            }
            None => Ok(None),
        };
        match result {
            Ok(Some(output)) if output.status.success() => {
                tracing::info!(target: "git.worktree", "git fetch {remote}/{branch} ok in {:?}", start.elapsed());
                FetchOutcome::Ok
            }
            Ok(Some(output)) => {
                let sanitized =
                    sanitize_remote_credentials(String::from_utf8_lossy(&output.stderr).trim());
                tracing::warn!(target: "git.worktree", "git fetch {remote}/{branch} failed: {sanitized}");
                FetchOutcome::Failed(if sanitized.is_empty() {
                    format!("git fetch exited with {}", output.status)
                } else {
                    sanitized
                })
            }
            Ok(None) => {
                tracing::warn!(target: "git.worktree",
                    "git fetch {remote}/{branch} timed out after {}s",
                    timeout.as_secs()
                );
                FetchOutcome::TimedOut
            }
            Err(e) => {
                tracing::warn!(
                    target: "git.command",
                    remote = %remote,
                    branch = %branch,
                    error = %e,
                    "git fetch spawn failed"
                );
                FetchOutcome::Skipped(format!("spawn failed: {e}"))
            }
        }
    }

    /// Fetches `branch` and records a non-`Ok` outcome as a warning. A repo
    /// without `remote` has nothing to fetch, so that is not a warning.
    fn fetch_with_warning(
        &self,
        warnings: &mut Vec<String>,
        remote: &str,
        branch: &str,
        requested: Instant,
    ) {
        let has_remote = open_repo_at(&self.repo_path).map_or(true, |repo| {
            !matches!(repo.find_remote(remote), Err(e) if e.code() == git2::ErrorCode::NotFound)
        });
        if !has_remote {
            tracing::info!(target: "git.worktree", "git fetch skipped: no remote {remote}");
            return;
        }
        static FETCHES: OnceLock<Mutex<HashMap<FetchKey, FetchSlot>>> = OnceLock::new();
        let repo =
            std::fs::canonicalize(&self.repo_path).unwrap_or_else(|_| self.repo_path.clone());
        let key = (repo, remote.to_string(), branch.to_string());
        let outcome = single_flight_fetch(
            FETCHES.get_or_init(Default::default),
            key,
            requested,
            || self.fetch_branch(remote, branch),
        );
        let detail = match outcome {
            FetchOutcome::Ok => return,
            FetchOutcome::Failed(msg) | FetchOutcome::Skipped(msg) => msg,
            FetchOutcome::TimedOut => "timed out after 10s".to_string(),
        };
        warnings.push(format!(
            "git fetch {remote} {branch} failed for {repo}: {detail}",
            repo = self.repo_path.display()
        ));
    }

    /// Create a worktree at `path` checking out `branch`.
    ///
    /// With `create_branch`, the branch starts at `base_branch` (else the
    /// detected default), resolved remote-first then local. Returns non-fatal
    /// warnings (stale fetches, a failed checkout step, a failed lock)
    /// for the caller to show.
    pub fn create_worktree(
        &self,
        branch: &str,
        path: &Path,
        create_branch: bool,
        base_branch: Option<&str>,
    ) -> Result<Vec<String>> {
        self.create_worktree_tracked(
            branch,
            path,
            create_branch,
            base_branch,
            &mut super::WorktreeCreation::default(),
            None,
        )
    }

    /// `requested` is when the caller asked for the create; a fetch that started
    /// before it is never reused. `None` means when the fetch step starts.
    pub(crate) fn create_worktree_tracked(
        &self,
        branch: &str,
        path: &Path,
        create_branch: bool,
        base_branch: Option<&str>,
        created: &mut super::WorktreeCreation,
        requested: Option<Instant>,
    ) -> Result<Vec<String>> {
        let mode = if create_branch {
            BranchMode::Create
        } else {
            BranchMode::Reuse
        };
        self.prepare_worktree(branch, path, mode, base_branch, created, requested)
            .map(|(warnings, _)| warnings)
    }

    /// Set up a checkout without publishing a new branch until attachment is ready.
    pub(crate) fn prepare_attachment_worktree(
        &self,
        branch: &str,
        path: &Path,
        create_branch: bool,
        base_branch: Option<&str>,
        created: &mut super::WorktreeCreation,
        reserved: bool,
    ) -> Result<(Vec<String>, Option<git2::Oid>)> {
        let mode = BranchMode::Attach {
            create_branch,
            reserved,
        };
        self.prepare_worktree(branch, path, mode, base_branch, created, None)
    }

    fn prepare_worktree(
        &self,
        branch: &str,
        path: &Path,
        mode: BranchMode,
        base_branch: Option<&str>,
        created: &mut super::WorktreeCreation,
        requested: Option<Instant>,
    ) -> Result<(Vec<String>, Option<git2::Oid>)> {
        *created = super::WorktreeCreation::default();
        let total_start = requested.unwrap_or_else(Instant::now);
        let mut warnings: Vec<String> = Vec::new();
        tracing::info!(target: "git.worktree",
            "worktree create: start branch={} path={}", branch, path.display());

        let reserved = matches!(mode, BranchMode::Attach { reserved: true, .. });
        match path.symlink_metadata() {
            Ok(metadata) if reserved && metadata.is_dir() && path.read_dir()?.next().is_none() => {}
            Ok(_) => return Err(GitError::WorktreeAlreadyExists(path.to_path_buf())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        // A stale entry at exactly this path may be one aoe locked, and prune
        // skips locked entries; siblings keep their locks.
        self.unlock_worktree(path);
        let t = Instant::now();
        self.prune_worktrees()?;
        tracing::info!(target: "git.worktree", "worktree create: prune done in {:?}", t.elapsed());

        let create_branch = matches!(
            mode,
            BranchMode::Create
                | BranchMode::Attach {
                    create_branch: true,
                    ..
                }
        );
        // The daemon's existing-branch attachment path discovers checkouts
        // via worktree_entries. Do not offer this one before its import proof
        // is published (or abandoned).
        let _initialization = if self.init_submodules && !reserved {
            Some(InitializationAdmission::reserve(path)?)
        } else {
            None
        };
        let mut deferred_tip = None;
        let t = Instant::now();
        let requested = requested.unwrap_or(t);
        if create_branch {
            let base = self.fetch_base(&mut warnings, base_branch, requested);
            tracing::info!(target: "git.worktree", "worktree create: fetch step done in {:?}", t.elapsed());
            let t = Instant::now();
            let repo = open_repo_at(&self.repo_path)?;
            let tip = Self::resolve_branch_base(&repo, base)?;
            if matches!(mode, BranchMode::Create) {
                repo.branch(branch, &repo.find_commit(tip)?, false)?;
                created.branch_created = Some(tip);
            } else {
                deferred_tip = Some(tip);
            }
            tracing::info!(target: "git.worktree", "worktree create: branch resolve done in {:?}", t.elapsed());
        } else {
            self.fetch_with_warning(&mut warnings, FETCH_REMOTE, branch, requested);
            tracing::info!(target: "git.worktree", "worktree create: fetch step done in {:?}", t.elapsed());
            let t = Instant::now();
            self.ensure_branch_exists(branch)?;
            tracing::info!(target: "git.worktree", "worktree create: branch resolve done in {:?}", t.elapsed());
        }

        // `^{commit}` cannot be a branch name; Git creates a detached checkout.
        let detached_revision = deferred_tip.map(|tip| format!("{tip}^{{commit}}"));
        let target = detached_revision.as_deref().unwrap_or(branch);
        let confirmed = match self.add_worktree(target, path, &mut warnings) {
            Ok(confirmed) => confirmed,
            Err(error) => {
                created.checkout_uncertain = path
                    .read_dir()
                    .map(|mut entries| entries.next().is_some() || !reserved)
                    .unwrap_or_else(|probe| probe.kind() != std::io::ErrorKind::NotFound);
                return Err(error);
            }
        };
        created.checkout_created = true;
        created.checkout_uncertain = !confirmed;

        // Relative, so the checkout resolves when mounted elsewhere.
        let t = Instant::now();
        Self::convert_git_file_to_relative(path)?;
        tracing::info!(target: "git.worktree",
            "worktree create: convert .git file done in {:?}", t.elapsed());

        let t = Instant::now();
        let submodule_status = if self.init_submodules {
            // A reserved attachment can lie inside an already-live session's
            // workspace. Do not infer exclusive initialization there.
            self.initialize_submodules(path, confirmed && !reserved)?
        } else {
            "disabled-by-config".to_string()
        };
        tracing::info!(target: "git.worktree",
            "worktree create: submodules ({}) done in {:?}", submodule_status, t.elapsed());

        if let Err(e) = self.lock_worktree(path) {
            let warning = format!(
                "could not lock worktree {} (cross-boundary prune protection unavailable): {}",
                path.display(),
                e
            );
            tracing::warn!(target: "git.worktree", "worktree create: {}", warning);
            warnings.push(warning);
        }

        tracing::info!(target: "git.worktree",
            "worktree create: TOTAL {:?} branch={} path={} warnings={}",
            total_start.elapsed(),
            branch,
            path.display(),
            warnings.len()
        );
        Ok((warnings, deferred_tip))
    }

    /// Fetches the base for a new branch. An explicit base uses the freshest
    /// remote that has it (fork plus `upstream`, #1511, #1029); otherwise the
    /// detected default. Returns the base, its remote, and whether it was explicit.
    fn fetch_base(
        &self,
        warnings: &mut Vec<String>,
        base_branch: Option<&str>,
        requested: Instant,
    ) -> (String, Option<String>, bool) {
        let (base, remote, explicit) = match base_branch.map(str::trim) {
            Some(base) if !base.is_empty() => {
                (base.to_string(), self.pick_remote_for_branch(base), true)
            }
            _ => {
                let info = self
                    .detect_default_branch_info()
                    .unwrap_or(DefaultBranchInfo {
                        name: "main".to_string(),
                        remote: None,
                    });
                (info.name, info.remote, false)
            }
        };
        let remote_name = remote.as_deref().unwrap_or(FETCH_REMOTE);
        self.fetch_with_warning(warnings, remote_name, &base, requested);
        (base, remote, explicit)
    }

    /// Branches from `<remote>/<base>`, then `origin/<base>`, then local
    /// `<base>`. An explicit base that resolves to none of them is
    /// `BranchNotFound` so a typo cannot anchor a session to a bystander
    /// commit; an autodetected one falls back to HEAD, then any local branch.
    fn resolve_branch_base(
        repo: &git2::Repository,
        (base, base_remote, explicit): (String, Option<String>, bool),
    ) -> Result<git2::Oid> {
        let branch_tip = |name: &str, kind| {
            repo.find_branch(name, kind)
                .ok()
                .and_then(|b| b.get().target())
        };
        let primary_remote = base_remote.as_deref().unwrap_or(FETCH_REMOTE);
        let direct_match = branch_tip(
            &format!("{primary_remote}/{base}"),
            git2::BranchType::Remote,
        )
        .or_else(|| {
            (primary_remote != FETCH_REMOTE)
                .then(|| branch_tip(&format!("{FETCH_REMOTE}/{base}"), git2::BranchType::Remote))
                .flatten()
        })
        .or_else(|| branch_tip(&base, git2::BranchType::Local));

        Ok(match direct_match {
            Some(oid) => oid,
            None if explicit => return Err(GitError::BranchNotFound(base)),
            None => repo
                .head()
                .ok()
                .and_then(|h| h.peel_to_commit().ok())
                .map(|c| c.id())
                .or_else(|| {
                    repo.branches(Some(git2::BranchType::Local))
                        .ok()?
                        .find_map(|b| b.ok().and_then(|(b, _)| b.get().target()))
                })
                .ok_or_else(|| {
                    GitError::WorktreeCommandFailed("No commits found to branch from".to_string())
                })?,
        })
    }

    /// An existing branch must be local or on some remote.
    fn ensure_branch_exists(&self, branch: &str) -> Result<()> {
        let repo = open_repo_at(&self.repo_path)?;
        if repo.find_branch(branch, git2::BranchType::Local).is_ok() {
            return Ok(());
        }
        let suffix = format!("/{branch}");
        let has_remote = repo
            .branches(Some(git2::BranchType::Remote))
            .ok()
            .is_some_and(|branches| {
                branches.filter_map(|b| b.ok()).any(|(b, _)| {
                    b.name()
                        .is_ok_and(|name| name.ends_with(&suffix) || name == branch)
                })
            });
        if has_remote {
            Ok(())
        } else {
            Err(GitError::BranchNotFound(branch.to_string()))
        }
    }

    /// `git worktree add`. Repo hooks never run: a sandbox could have written
    /// them. A failure after the checkout exists leaves a usable worktree, so
    /// it becomes a warning.
    fn add_worktree(&self, branch: &str, path: &Path, warnings: &mut Vec<String>) -> Result<bool> {
        let t = Instant::now();
        let output = {
            let repo = repo_lock(&self.repo_path);
            let _held = lock(&repo);
            crate::git::command::run_git(
                &self.repo_path,
                ["worktree", "add", path_str(path)?, branch],
            )?
        };
        let add_elapsed = t.elapsed();

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let combined = match (stdout.is_empty(), stderr.is_empty()) {
                (true, true) => "git worktree add failed".to_string(),
                (false, true) => stdout,
                (true, false) => stderr,
                (false, false) => format!("{stdout}\n{stderr}"),
            };
            let combined = sanitize_remote_credentials(&combined);
            if path.exists() && path.join(".git").exists() {
                let warning = format!(
                    "git worktree add failed for {} (worktree created, output below):\n{}",
                    path.display(),
                    combined.trim()
                );
                tracing::warn!(target: "git.worktree", "worktree create: {}", warning);
                warnings.push(warning);
            } else if self.worktree_path_for_branch(branch)?.is_some() {
                // Porcelain rather than git's localized diagnostic.
                return Err(GitError::BranchAlreadyCheckedOut(branch.to_string()));
            } else {
                return Err(classify_worktree_add_failure(&combined, branch));
            }
        }

        // The stats walk covers the whole checkout, so only pay for it when logged.
        if tracing::enabled!(tracing::Level::INFO) {
            let stats = walk_worktree_stats(path);
            tracing::info!(target: "git.worktree",
                "worktree create: git worktree add done in {:?} ({} files, {} bytes checked out{})",
                add_elapsed,
                stats.file_count,
                stats.total_bytes,
                if stats.capped { ", walk capped" } else { "" }
            );
        }
        Ok(output.status.success())
    }

    fn initialize_submodules(&self, worktree_path: &Path, exclusive: bool) -> Result<String> {
        let gitmodules_path = worktree_path.join(".gitmodules");
        if !gitmodules_path.is_file() {
            return Ok("none".to_string());
        }
        let submodule_count = std::fs::read_to_string(&gitmodules_path)
            .map(|s| {
                s.lines()
                    .filter(|l| l.trim_start().starts_with("[submodule"))
                    .count()
            })
            .unwrap_or(0);

        // `-c` flags reach the child clones through `GIT_CONFIG_PARAMETERS`.
        let run = |subcommand: &[&str]| {
            let mut args: Vec<String> = Vec::new();
            #[cfg(test)]
            for config in &self.submodule_config {
                args.push("-c".to_string());
                args.push(config.clone());
            }
            args.extend(subcommand.iter().map(|arg| arg.to_string()));
            crate::git::command::run_git(worktree_path, &args)
        };
        let mut provenance = exclusive
            .then(|| Initialization::begin(&self.repo_path, worktree_path))
            .flatten();
        // `init` registers each URL in the shared config, so it takes the repo
        // lock; the clones in `update` do not. `--init` there only reaches nested ones.
        let init = {
            let repo = repo_lock(&self.repo_path);
            let _held = lock(&repo);
            run(&["submodule", "init"])?
        };
        let output = if init.status.success() {
            // Hooks are disabled by run_git. Do not attest a snapshot if a
            // template, custom update, or checkout filter may have written refs.
            // Conditional includes could activate only in a nested clone.
            if provenance.is_some() && !submodule_import_is_eligible(run) {
                provenance = None;
            }
            if provenance.is_some() {
                // Avoid copying even the system default template into a clone
                // whose refs we intend to attribute to this initialization.
                run(&[
                    "-c",
                    "init.templateDir=",
                    "submodule",
                    "update",
                    "--init",
                    "--recursive",
                ])?
            } else {
                run(&["submodule", "update", "--init", "--recursive"])?
            }
        } else {
            init
        };
        if output.status.success() {
            if let Some(provenance) = provenance {
                if let Err(error) = provenance.finish() {
                    tracing::debug!(target: "git.worktree", %error, "submodule provenance unavailable");
                }
            }
            return Ok(format!("initialized count={}", submodule_count));
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let message = if stderr.is_empty() {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        } else {
            stderr
        };
        let message = sanitize_remote_credentials(&message);
        let lower = message.to_ascii_lowercase();
        if lower.contains("transport 'file' not allowed")
            || lower.contains("transport \"file\" not allowed")
            || lower.contains("disallowed by protocol.file.allow")
        {
            tracing::warn!(target: "git.worktree",
                "skipping submodule initialization in {} because git blocked local file transport: {}",
                worktree_path.display(),
                message
            );
            return Ok(format!(
                "skipped:file-transport-blocked count={}",
                submodule_count
            ));
        }
        Err(GitError::WorktreeCommandFailed(if message.is_empty() {
            "git submodule update --init --recursive failed".to_string()
        } else {
            message
        }))
    }
}

static INITIALIZING: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

struct InitializationAdmission(PathBuf);

impl InitializationAdmission {
    fn reserve(path: &Path) -> Result<Self> {
        let resolved = canonicalize_or_raw(path);
        if !lock(&INITIALIZING)
            .get_or_insert_with(HashSet::new)
            .insert(resolved.clone())
        {
            return Err(GitError::WorktreeAlreadyExists(path.to_path_buf()));
        }
        Ok(Self(resolved))
    }
}

impl Drop for InitializationAdmission {
    fn drop(&mut self) {
        if let Some(paths) = lock(&INITIALIZING).as_mut() {
            paths.remove(&self.0);
        }
    }
}

/// The listing already resolved the path, including any symlink aliases.
pub(super) fn initialization_in_progress(canonical_checkout: &Path) -> bool {
    lock(&INITIALIZING)
        .as_ref()
        .is_some_and(|paths| paths.contains(canonical_checkout))
}

fn submodule_import_is_eligible(
    run: impl Fn(&[&str]) -> std::io::Result<std::process::Output>,
) -> bool {
    // These are also read by the child clones. Leave the initialization path
    // (but not the proof) alone if a caller redirects Git's storage or config.
    const REDIRECTS: &[&str] = &[
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_CONFIG",
    ];
    if REDIRECTS.iter().any(|key| std::env::var_os(key).is_some())
        || std::env::var_os("GIT_TEMPLATE_DIR").is_some_and(|value| !value.is_empty())
    {
        return false;
    }
    let configured = run(&["config", "--includes", "--null", "--name-only", "--list"]);
    configured.is_ok_and(|output| {
        output.status.success()
            && output.stderr.is_empty()
            && !output.stdout.split(|byte| *byte == 0).any(|key| {
                key.starts_with(b"includeif.")
                    || key.starts_with(b"filter.")
                    || (key.starts_with(b"submodule.") && key.ends_with(b".update"))
                    || key == b"init.templatedir"
            })
    })
}

#[derive(Default)]
struct WorktreeWalkStats {
    file_count: u64,
    total_bytes: u64,
    capped: bool,
}

/// File count and size of a checkout, for logging only: skips the root `.git`,
/// does not follow symlinks, and stops below depth 6.
fn walk_worktree_stats(root: &Path) -> WorktreeWalkStats {
    const MAX_DEPTH: usize = 6;

    fn visit(dir: &Path, depth: usize, stats: &mut WorktreeWalkStats) {
        if depth > MAX_DEPTH {
            stats.capped = true;
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if depth == 0 && entry.file_name() == ".git" {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                visit(&entry.path(), depth + 1, stats);
            } else if metadata.is_file() {
                stats.file_count += 1;
                stats.total_bytes += metadata.len();
            }
        }
    }

    let mut stats = WorktreeWalkStats::default();
    visit(root, 0, &mut stats);
    stats
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::git::test_support::{commit, init_repo, run_git};
    use git2::{BranchType, Oid, Repository};
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::TempDir;

    #[test]
    fn a_fetch_is_shared_only_with_creates_requested_before_it_started() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let slots = Mutex::new(HashMap::new());
        let runs = AtomicUsize::new(0);
        let key = || {
            (
                PathBuf::from("/repo"),
                "origin".to_string(),
                "main".to_string(),
            )
        };
        let fetch = |outcome: FetchOutcome| {
            runs.fetch_add(1, Ordering::SeqCst);
            outcome
        };
        let requested = Instant::now();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (slots, fetch) = (&slots, &fetch);
        std::thread::scope(|scope| {
            let leader = scope.spawn(move || {
                single_flight_fetch(slots, key(), requested, || {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    fetch(FetchOutcome::Ok)
                })
            });
            started_rx.recv().unwrap();
            let follower = scope.spawn(|| {
                single_flight_fetch(slots, key(), requested, || fetch(FetchOutcome::TimedOut))
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            // map + leader + follower: the follower holds the flight before the leader ends.
            while !matches!(lock(slots).get(&key()),
                Some(FetchSlot::InFlight(_, flight)) if Arc::strong_count(flight) >= 3)
            {
                assert!(
                    Instant::now() < deadline,
                    "follower never joined the flight"
                );
                std::thread::yield_now();
            }
            release_tx.send(()).unwrap();
            assert_eq!(leader.join().unwrap(), FetchOutcome::Ok);
            assert_eq!(follower.join().unwrap(), FetchOutcome::Ok);
        });
        assert_eq!(slots.lock().unwrap().len(), 1);
        let call = |requested| {
            single_flight_fetch(slots, key(), requested, || fetch(FetchOutcome::TimedOut))
        };
        assert_eq!(
            call(requested),
            FetchOutcome::Ok,
            "requested before the fetch started"
        );
        let later = Instant::now()
            .checked_add(Duration::from_millis(1))
            .unwrap();
        assert_eq!(
            call(later),
            FetchOutcome::TimedOut,
            "requested after: runs its own"
        );
        // A create that arrives while an older fetch runs must not join it.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let older = Instant::now()
                .checked_add(Duration::from_millis(1))
                .unwrap();
            let leader = scope.spawn(move || {
                single_flight_fetch(slots, key(), older, || {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    fetch(FetchOutcome::Ok)
                })
            });
            started_rx.recv().unwrap();
            let arrived = Instant::now()
                .checked_add(Duration::from_millis(1))
                .unwrap();
            assert_eq!(
                call(arrived),
                FetchOutcome::TimedOut,
                "arrived while an older fetch ran: runs its own"
            );
            release_tx.send(()).unwrap();
            assert_eq!(leader.join().unwrap(), FetchOutcome::Ok);
        });
        assert_eq!(runs.load(Ordering::SeqCst), 4);
    }

    fn branch_tip(repo: &Repository, name: &str) -> Oid {
        repo.find_branch(name, BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap()
            .id()
    }

    /// `origin` (a fork) and `upstream` both carry `branch`; upstream is one
    /// commit ahead. Returns the dirs to keep alive, the local clone, and the
    /// upstream and origin tips.
    pub(in crate::git::worktree) fn fork_upstream_layout(
        branch: &str,
    ) -> (Vec<TempDir>, PathBuf, Oid, Oid) {
        let refname = format!("refs/heads/{branch}");
        let seed = |dir: &TempDir| {
            let repo = Repository::init_bare(dir.path()).unwrap();
            repo.set_head(&refname).unwrap();
            let a = commit(
                &repo,
                Some(&refname),
                &[("file.txt", b"hello")],
                &[],
                Some(1_700_000_000),
            );
            (repo, a)
        };
        let upstream_dir = TempDir::new().unwrap();
        let (upstream, a) = seed(&upstream_dir);
        let upstream_tip = commit(
            &upstream,
            Some(&refname),
            &[("file2.txt", b"world")],
            &[a],
            Some(1_700_001_000),
        );
        let origin_dir = TempDir::new().unwrap();
        let (_, origin_tip) = seed(&origin_dir);

        let local_dir = TempDir::new().unwrap();
        Repository::clone(origin_dir.path().to_str().unwrap(), local_dir.path()).unwrap();
        run_git(
            local_dir.path(),
            &[
                "remote",
                "add",
                "upstream",
                upstream_dir.path().to_str().unwrap(),
            ],
        );
        run_git(local_dir.path(), &["fetch", "upstream"]);
        let local = local_dir.path().to_path_buf();
        (
            vec![upstream_dir, origin_dir, local_dir],
            local,
            upstream_tip,
            origin_tip,
        )
    }

    #[test]
    fn remote_credentials_are_redacted() {
        for (input, want) in [
            (
                "fatal: unable to access 'https://alice:supersecret@github.com/foo/bar.git/': 404",
                "fatal: unable to access 'https://<redacted>@github.com/foo/bar.git/': 404",
            ),
            (
                "Could not read from remote ssh://git:tokenval@example.com:22/foo",
                "Could not read from remote ssh://<redacted>@example.com:22/foo",
            ),
            (
                "fatal: 'origin' does not appear to be a git repository",
                "fatal: 'origin' does not appear to be a git repository",
            ),
            (
                "fatal: unable to access 'https://github.com/foo/bar.git/'",
                "fatal: unable to access 'https://github.com/foo/bar.git/'",
            ),
            // SCP-style has no URL userinfo to redact.
            (
                "fatal: Could not read from remote: git@github.com:foo/bar.git",
                "fatal: Could not read from remote: git@github.com:foo/bar.git",
            ),
        ] {
            assert_eq!(sanitize_remote_credentials(input), want);
        }

        for wording in [
            "fatal: 'feature/foo' is already used by worktree at '/tmp/repo-worktrees/feature-foo'",
            "fatal: 'feature/foo' is already checked out at '/tmp/other'",
        ] {
            assert!(matches!(
                classify_worktree_add_failure(wording, "feature/foo"),
                GitError::BranchAlreadyCheckedOut(b) if b == "feature/foo"
            ));
        }
        match classify_worktree_add_failure(
            "fatal: unable to access 'https://alice:supersecret@github.com/foo/bar.git/': 403",
            "feature/foo",
        ) {
            GitError::WorktreeCommandFailed(msg) => assert!(!msg.contains("supersecret"), "{msg}"),
            other => panic!("expected WorktreeCommandFailed, got {other:?}"),
        }
    }

    #[test]
    fn create_worktree_resolves_branch_bases() {
        let (dirs, local, upstream_tip, origin_tip) = fork_upstream_layout("main");
        let repo = Repository::open(&local).unwrap();
        let git_wt = GitWorktree::new(local.clone()).unwrap();
        let parent = TempDir::new().unwrap();

        // #1511: an explicit base comes from the freshest remote.
        git_wt
            .create_worktree("hotfix", &parent.path().join("hotfix"), true, Some("main"))
            .unwrap();
        assert_eq!(branch_tip(&repo, "hotfix"), upstream_tip);
        assert_ne!(upstream_tip, origin_tip);

        // #948: a local-only base is honored rather than the default tip.
        repo.branch("release", &repo.find_commit(origin_tip).unwrap(), false)
            .unwrap();
        git_wt
            .create_worktree(
                "from-release",
                &parent.path().join("rel"),
                true,
                Some("release"),
            )
            .unwrap();
        assert_eq!(branch_tip(&repo, "from-release"), origin_tip);

        // A typo'd explicit base is an error, not a worktree off HEAD.
        let typo = parent.path().join("typo");
        assert!(matches!(
            git_wt.create_worktree("typo", &typo, true, Some("maain")),
            Err(GitError::BranchNotFound(name)) if name == "maain"
        ));
        assert!(!typo.exists());

        // An existing branch only on a remote is checked out.
        let upstream = Repository::open_bare(dirs[0].path()).unwrap();
        upstream
            .branch(
                "remote-only",
                &upstream.find_commit(upstream_tip).unwrap(),
                false,
            )
            .unwrap();
        run_git(&local, &["fetch", "upstream"]);
        let remote_only = parent.path().join("remote-only");
        git_wt
            .create_worktree("remote-only", &remote_only, false, None)
            .unwrap();
        assert!(remote_only.join(".git").is_file());
        assert!(matches!(
            git_wt.create_worktree("missing", &parent.path().join("missing"), false, None),
            Err(GitError::BranchNotFound(_))
        ));

        // The same branch cannot be checked out twice.
        assert!(matches!(
            git_wt.create_worktree("main", &parent.path().join("again"), false, None),
            Err(GitError::BranchAlreadyCheckedOut(b)) if b == "main"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn create_worktree_turns_fetch_failures_into_warnings_and_skips_repo_hooks() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "AOE_WORKTREE_HOOK_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let module = module_path!().split_once("::").unwrap().1;
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    &format!(
                        "{module}::create_worktree_turns_fetch_failures_into_warnings_and_skips_repo_hooks"
                    ),
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS");
            let output = crate::process::run_with_timeout_process_group(
                &mut command,
                std::time::Duration::from_secs(30),
            )
            .unwrap()
            .expect("worktree hook test child timed out");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let (dir, repo) = init_repo();
        let bogus = dir.path().join("does-not-exist.git");
        run_git(
            dir.path(),
            &["remote", "add", "origin", bogus.to_str().unwrap()],
        );
        let hook = dir.path().join(".git/hooks/post-checkout");
        let marker = dir.path().join("hook-ran");
        repo.config()
            .unwrap()
            .set_str("core.hooksPath", hook.parent().unwrap().to_str().unwrap())
            .unwrap();
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let wt_parent = TempDir::new().unwrap();
        let wt_path = wt_parent.path().join("wt");
        let warnings = GitWorktree::new(dir.path().to_path_buf())
            .unwrap()
            .create_worktree("new-feature", &wt_path, true, None)
            .unwrap()
            .join("\n");
        assert!(wt_path.join(".git").exists());
        assert!(!marker.exists(), "a repo hook ran on the host");
        for fragment in ["git fetch", "failed for"] {
            assert!(
                warnings.contains(fragment),
                "missing {fragment:?}: {warnings}"
            );
        }
    }
}
