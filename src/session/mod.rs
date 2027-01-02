//! Session management module

pub mod account_pool;
pub mod anchored_fs;
pub mod artifacts;
pub mod attach_project;
pub mod builder;
pub mod capture;
pub mod cityhall_bundle;
pub mod civilizations;
pub mod claim;
// Discovery of on-disk Claude Code sessions. Lives here rather than under
// `acp` because terminal/tmux import via the CLI does not involve ACP.
pub mod claude_import;
pub mod config;
pub mod conversation_carry;
// Depends on `crate::acp` (Event / event store) and is only driven from the
// serve daemon. See #2808.
pub mod conversation_summary;
pub mod deletion;
pub mod diff_base;
pub mod environment;
pub mod fork;
mod groups;
pub mod idle_reap;
pub mod import;
mod instance;

#[derive(Debug, thiserror::Error)]
#[error("Terminal view cannot adopt an existing pane without a launch receipt. Inspect the pane and close it when safe before switching again.")]
pub struct UnreceiptedTerminalPane;
pub mod lifecycle;
pub mod mcp;
mod move_journal;
pub mod orphans;
pub mod path_identity;
pub mod poller;
pub mod projection;
pub mod projects;
pub mod purge_owners;
pub mod recovery;
pub mod rename_transaction;
pub mod restart;
pub mod sandbox_login;
pub mod sandbox_store_reclaim;
pub mod scratch;
pub(crate) mod serde_helpers;
pub mod skills_model;
pub mod smart_rename;
pub mod status_change;
pub mod stop;
mod storage;
pub mod sync;
#[cfg(any(test, debug_assertions))]
pub mod test_support;
#[cfg(test)]
pub(crate) use instance::persisted_sample::instance as persisted_instance_sample;
pub mod trash;
pub mod unused;
pub mod worktree_edit;
pub mod worktree_reconcile;

pub use crate::sound::SoundConfig;
pub use crate::status_hooks::StatusHookConfig;
pub use anchored_fs::AnchoredDir;
pub use capture::is_valid_session_id;
pub use config::{
    get_telemetry_settings, get_update_settings, load_config, update_app_state, update_config,
    validate_snooze_duration, AgentRuntimeConfig, CapabilityGrant, Config, ContainerRuntimeName,
    DefaultTerminalMode, GroupByMode, PluginConfig, RowTagMode, SandboxConfig, SessionConfig,
    TelemetryConfig, ThemeConfig, TmuxSettingMode, UpdatesConfig, VolumeIgnoresStrategy,
    WorktreeConfig,
};
pub use environment::user_shell;
pub use environment::{validate_env_entries, validate_env_entry};
pub use fork::{ForkDenied, ForkParentRef, ForkSeed};
pub use groups::{
    append_archived_section, append_archived_section_by_project, append_hidden_section,
    append_trash_section, archived_project_sub_path, flatten_tree, flatten_tree_all_profiles,
    hiding_group, is_archived_section_path, is_hidden_section_path, is_synthetic_project_header,
    is_trash_section_path, is_within_archived_section, is_within_trash_section, listed_in_hidden,
    project_group_display_name, Group, GroupTree, Item, ARCHIVED_SECTION_NAME,
    ARCHIVED_SECTION_PATH, HIDDEN_SECTION_PATH, SCRATCH_GROUP_NAME, SCRATCH_GROUP_PATH,
    TRASH_SECTION_NAME, TRASH_SECTION_PATH,
};
/// Shared by the sorter and the row renderer so a row shows the pin mark exactly
/// when the list lifts it.
pub use groups::{is_live_pin, pinned_workspaces};
#[cfg(any(test, debug_assertions))]
pub use instance::before_start_slot_waiters;
pub use instance::generate_id;
#[cfg(any(test, debug_assertions))]
pub use instance::install_aliases;
pub use instance::resume_profile_config;
#[cfg(all(unix, any(test, debug_assertions)))]
pub use instance::test_helpers::{frozen_test_helper, install_running_codex_sandbox};
#[cfg(any(test, debug_assertions))]
pub use instance::test_helpers::{publish_host_pi_transcript, seed_claude_transcript};
#[cfg(any(test, debug_assertions))]
pub use instance::ActiveExecution;
pub(crate) use instance::CaptureContext;
pub use instance::DestinationContainerDeferred;
pub use instance::FirstTurnHandoff;
pub use instance::LastError;
pub use instance::MintedLaunch;
pub use instance::ScheduledPrompt;
pub use instance::UnwrittenPin;
pub use instance::{
    compose_initial_prompt, initial_prompt_title_text, sandbox_login_command, AuxiliaryObservation,
    AuxiliaryTarget, ConversationBinding, ConversationProvenance, DetectionState,
    DirectoryIdentity, EnsureReadyError, EnsureReadyOutcome, ExecutionBinding, ExecutionLocation,
    Instance, LaunchDeclaration, LaunchIndeterminateCause, LaunchSidOutcome, LegacyToolAdoption,
    LegacyToolIdentity, LegacyToolObservation, LifecycleOperation, LifecycleReservation,
    LifecycleReservationError, ManagedResumeCause, PaneObservation, PanePresence,
    PendingInitialTurn, PluginCreateIdempotency, PollerStart, SandboxConfigUnreadable, SandboxInfo,
    SandboxLoginRequired, SandboxLoginUnsupported, SessionBucket, SessionGone, StartBlocked,
    StartOutcome, Status, SuggestionOrigin, TerminalInfo, TmuxServerIdentity, View, WorkspaceInfo,
    WorkspaceRepo, WorktreeInfo, MAX_INITIAL_PROMPT_BYTES, TMUX_SERVER_UNREACHABLE_ERROR,
    TMUX_SESSION_GONE_ERROR,
};
pub use instance::{
    duplicate_session_error, is_duplicate_session, persist_session_guarded,
    persist_session_with_storage, HostHookApprovalRequired, PaneNotRunning, PassiveStatusPatch,
    ResumeIntent, SidWrite, ToolLaunchUnavailable,
};
pub use instance::{
    forget_before_start_resolution, BeforeStartHook, BeforeStartHookError, Releasing,
};
pub use instance::{
    host_hook_agent, host_hook_declared_agent, host_hook_disclosure,
    host_hook_disclosure_config_with_repo, host_hook_post_install_notes,
    sidecar_host_config_path_for, HostHookDisclosure,
};
pub use instance::{is_terminated, resolved_agent_for, UNBOUND_STORE_HINT};
pub use instance::{
    ConversationState, LaunchFinalizationPending, LaunchReservation, ManagedResumeRefused,
    PinnedLaunchExited, ResumeAttemptPolicy, ResumeLaunchOptions, ResumeProfileConfig,
    RevivalStateChangedBeforeRemoval, TerminalContextResume,
};
pub use instance::{
    ErrorBlockingScope, ErrorEvidenceGeneration, ErrorEvidenceSource, ErrorOperation, ErrorOrigin,
    OperationErrorEvidence, RuntimeEvidence,
};
pub use instance::{Held, SandboxPin, Unserved};
pub use instance::{ModeEvidence, CAPTURE_FAILED_RULE, PANE_UNREADABLE_RULE};
pub use instance::{NativeInputError, NativeInputFence};
pub use instance::{
    TerminalHandoffContext, TerminalHandoffIntent, TerminalHandoffKey, TerminalHandoffOutcome,
    TerminalHandoffStage, TerminalHandoffUnbornFence,
};
#[cfg(any(test, debug_assertions))]
pub use instance::{TmuxAbsence, TMUX_SESSION_GONE_LEAD};
#[cfg(any(test, debug_assertions))]
pub use move_journal::{record as record_move_journal, MoveJournalEntry, MOVE_JOURNAL_VERSION};
pub use projection::project_recovery;
pub use projection::{
    RecoveryActions, SessionRecovery, SessionRecoveryAction, SessionRecoveryReason,
    SessionRecoveryRequest,
};
#[cfg(any(test, debug_assertions))]
pub use storage::observe_lock_contention_for_test;
#[cfg(unix)]
pub(crate) use storage::replace_file_no_follow_as;
pub use storage::{
    acquire_session_identity_lock, try_acquire_session_identity_lock,
    try_acquire_session_title_lock,
};
pub use storage::{
    duplicate_reports, reconcile_profile_duplicates, DuplicateIdReport, ProfileMovePlan,
};
pub use storage::{
    try_acquire_terminal_handoff_driver, with_storages_locked, TerminalHandoffDriver,
};
pub use storage::{InvalidSessionMutation, SessionsFileCache};

use std::sync::atomic::{AtomicBool, Ordering};

/// Process-wide cache of the `session.unread_indicator` toggle (default on).
/// The TUI refreshes it via [`set_unread_enabled`] on startup and whenever
/// config is re-applied, so a runtime settings change takes effect without a
/// restart. Defaults to `true` so the feature is on out of the box before the
/// first config apply. Read on the hot render path, hence a plain atomic load
/// rather than threading the flag through every caller.
static UNREAD_ENABLED: AtomicBool = AtomicBool::new(true);

/// Whether the unread-session indicator feature is enabled.
pub fn unread_enabled() -> bool {
    UNREAD_ENABLED.load(Ordering::Relaxed)
}

/// Update the cached unread-indicator flag from resolved config.
pub fn set_unread_enabled(on: bool) {
    UNREAD_ENABLED.store(on, Ordering::Relaxed);
}

pub use anchored_fs::ResolvedDataFile;
/// Process-wide cache of `session.preview_link_prefixes`, read where OSC 8
/// targets are extracted, off the TUI thread.
static PREVIEW_LINK_PREFIXES: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Whether a pane link to `url` is worth keeping under the cached prefixes.
pub fn preview_link_openable(url: &str) -> bool {
    let prefixes = PREVIEW_LINK_PREFIXES
        .read()
        .unwrap_or_else(|e| e.into_inner());
    crate::util::is_openable_link(url, &prefixes)
}

/// Update the cached preview link prefixes from resolved config.
pub fn set_preview_link_prefixes(prefixes: &[String]) {
    *PREVIEW_LINK_PREFIXES
        .write()
        .unwrap_or_else(|e| e.into_inner()) = prefixes.to_vec();
}
pub use aoe_daemon_client::SessionScope;
pub use config::profile_config::{
    load_profile_config, merge_configs, resolve_config, resolve_config_or_warn,
    save_profile_config, update_profile_config, validate_capability_format,
    validate_check_interval, validate_env_format, validate_memory_limit, validate_network_format,
    validate_port_mapping_format, validate_security_opt_format, validate_server_format,
    validate_systemd_slice, validate_volume_format, validate_volume_ignore_format, ProfileConfig,
};
pub use config::repo_config::{
    check_repo_trust, execute_hooks, execute_hooks_in_container, load_repo_config,
    merge_repo_config, profile_to_repo_config, repo_config_to_profile, resolve_config_with_repo,
    resolve_config_with_repo_or_warn, save_repo_config, trust_repo, HookTimeout, HooksConfig,
    RepoConfig, RepoTrust, TrustSurface,
};
pub use projects::{Project, ProjectOverrides, ProjectScope};
pub use recovery::HookTimeoutScope;
#[cfg(test)]
pub(crate) use storage::migration_backups;
pub(crate) use storage::publish_migration_snapshot;
pub use storage::{
    acquire_migration_lifecycle_lock, acquire_open_storage_flock, acquire_recovery_identity_lock,
    acquire_recovery_storage_flock, acquire_session_title_lock, acquire_storage_flock,
    acquire_storage_shared_flock, atomic_write, backup_before_migration, read_file_no_follow,
    read_file_no_follow_bytes, remove_file_no_follow_if, replace_file_no_follow,
    resolve_symlink_chain, try_acquire_storage_flock, CaptureStorage, GroupMovePlan, LaunchConfig,
    LifecycleRelease, LockedDataFile, NativeStoreUnavailable, ProfileMoveRejected,
    RefusedLaunchRelease, SessionCommitApplied, SessionMutation, SessionStore, StorageFlock,
    StorageTransition, MAX_SYMLINK_HOPS, STORAGE_LOCK_FILENAME,
};
pub use storage::{
    load_recent_projects, load_workspace_ordering, recent_project_entry_for, record_recent_project,
    update_workspace_ordering, RecentProjectEntry, Storage, WorkspaceOrdering,
};

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
#[derive(Debug)]
pub struct LoadSource(pub std::path::PathBuf);

impl std::fmt::Display for LoadSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Unable to load {}",
            safe_load_label(&self.0.to_string_lossy())
        )
    }
}

/// Unicode bidirectional-format characters (category Cf): `char::is_control()`
/// only covers Cc, so these pass through unblocked otherwise. Left in a
/// display label, they let the rendered text reorder relative to what's
/// stored (Trojan-Source-style spoofing, e.g. CVE-2021-42574) in shared UI
/// surfaces. This is the same set rustc's own bidi lint blocks in source
/// literals.
pub const BIDI_CONTROL_CHARS: &[char] = &[
    '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}', // LRE RLE PDF LRO RLO
    '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', // LRI RLI FSI PDI
];

pub fn safe_load_label(value: &str) -> String {
    let mut safe = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_control() {
            safe.extend(character.escape_default());
        } else {
            safe.push(character);
        }
    }
    safe
}

pub fn sanitized_load_failure(error: &anyhow::Error) -> String {
    if matches!(
        error.downcast_ref::<crate::daemon::RuntimeConnectionError>(),
        Some(crate::daemon::RuntimeConnectionError::Protocol)
    ) {
        return "Daemon runtime protocol is incompatible. Run `aoe serve --restart`, then reconnect.".to_owned();
    }
    match error.downcast_ref::<LoadSource>() {
        Some(source) => format!("Unable to load {}. Repair this file, then wait for a fresh runtime snapshot.", safe_load_label(&source.0.to_string_lossy())),
        None => "Native metadata is unavailable. Last complete state retained. Check daemon diagnostics; no file has been reset.".to_owned(),
    }
}

/// App dir name under the XDG config base (`$XDG_CONFIG_HOME`, default
/// `~/.config`). Always used on Linux; used on macOS when the user opts into
/// the XDG layout (see `get_app_dir_path` and issue #1948). Debug builds use
/// a `-dev` suffix so a `cargo run` instance shares no state with an installed
/// release binary.
pub const APP_DIR_NAME_XDG: &str = if cfg!(debug_assertions) {
    "agent-of-empires-dev"
} else {
    "agent-of-empires"
};

/// Home-dotfile app dir name (under `$HOME`). The default on macOS and the
/// only location on Windows. Debug builds use a `-dev` suffix; see
/// `APP_DIR_NAME_XDG`.
pub const APP_DIR_NAME_OTHER: &str = if cfg!(debug_assertions) {
    ".agent-of-empires-dev"
} else {
    ".agent-of-empires"
};

/// Resolve the XDG-style config base directory: `$XDG_CONFIG_HOME` when set to
/// an absolute path, otherwise `~/.config`.
///
/// On Linux this matches `dirs::config_dir()`. macOS uses it for the XDG layout
/// (rather than `dirs::config_dir()`, which there resolves to `~/Library/
/// Application Support`) so a dotfile manager like chezmoi can share one global
/// config path with Linux. See issue #1948.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn xdg_config_base() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        if dir.is_absolute() {
            return Ok(dir);
        }
    }
    Ok(dirs::home_dir()
        .ok_or_else(|| anyhow::anyhow!("Cannot find home directory"))?
        .join(".config"))
}

/// Whether `$XDG_CONFIG_HOME` is set to an absolute path, i.e. the user has
/// meaningfully opted into the XDG layout. A relative or empty value is ignored
/// per the XDG spec (and by [`xdg_config_base`]), so it does not count.
#[cfg(target_os = "macos")]
fn xdg_config_home_set() -> bool {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(|v| std::path::Path::new(&v).is_absolute())
        .unwrap_or(false)
}

/// The XDG and the home-dotfile app dir. The names are passed in because a build also looks at the
/// other namespace's pair.
#[cfg(target_os = "macos")]
fn macos_app_dirs(xdg_name: &str, legacy_name: &str) -> Option<(PathBuf, PathBuf)> {
    let xdg = xdg_config_base().ok()?.join(xdg_name);
    Some((xdg, dirs::home_dir()?.join(legacy_name)))
}

#[cfg(target_os = "macos")]
fn macos_app_dir(xdg_name: &str, legacy_name: &str) -> Option<PathBuf> {
    let (xdg, legacy) = macos_app_dirs(xdg_name, legacy_name)?;
    Some(resolve_app_dir_with_fallback(
        xdg,
        legacy,
        starts_fresh_in_xdg,
    ))
}

#[cfg(target_os = "macos")]
fn starts_fresh_in_xdg(xdg: &Path) -> bool {
    let account = nix::unistd::User::from_uid(nix::unistd::getuid());
    let account = account.ok().flatten().map(|user| user.dir);
    xdg_config_home_set()
        && dirs::home_dir().is_some_and(|home| xdg_belongs_to(xdg, &home, account.as_deref()))
}

/// Whether `$XDG_CONFIG_HOME` was meant for this `HOME`. A test that changes only `HOME` still
/// inherits the user's own, and must not create an app dir there.
#[cfg(any(target_os = "macos", test))]
fn xdg_belongs_to(xdg: &Path, home: &Path, account_home: Option<&Path>) -> bool {
    xdg.starts_with(home) || account_home.is_none_or(|account| same_dir(account, home))
}

#[cfg(any(target_os = "macos", test))]
fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Whether somebody uses aoe in `dir`. A start alone writes none of these files. What can't be
/// read inside an existing `dir` counts as there, or aoe would silently use the other one.
#[cfg(any(target_os = "macos", test))]
fn holds_install(dir: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let absent = |error: std::io::Error| matches!(error.kind(), NotFound | NotADirectory);
    let used = |dir: &Path| {
        ["config.toml", "sessions.json", "projects.json", "mcp.json"]
            .iter()
            // A link counts too: the dotfiles it points into may not be mounted yet.
            .any(|file| !dir.join(file).symlink_metadata().is_err_and(absent))
    };
    let in_profile = || match fs::read_dir(dir.join("profiles")) {
        Ok(mut profiles) => profiles.any(|entry| entry.map_or(true, |entry| used(&entry.path()))),
        Err(error) => !absent(error),
    };
    dir.exists() && (used(dir) || in_profile())
}

/// The macOS app dir, without ever moving data. The one that holds an install wins, and the XDG
/// one if both do, so that a `~/.config` tree synced from Linux is picked up (#1948). If neither
/// does, the one that exists wins, XDG first. Only if there is none yet, `fresh_xdg` decides: it
/// looks up the account, which can be slow.
#[cfg(any(target_os = "macos", test))]
fn resolve_app_dir_with_fallback(
    xdg: PathBuf,
    legacy: PathBuf,
    fresh_xdg: impl FnOnce(&Path) -> bool,
) -> PathBuf {
    let use_xdg = if holds_install(&xdg) {
        true
    } else if holds_install(&legacy) {
        false
    } else {
        xdg.exists() || (!legacy.exists() && fresh_xdg(&xdg))
    };
    if use_xdg {
        xdg
    } else {
        legacy
    }
}

/// Keeps the first choice for a pair of dirs, so that one that appears later does not take a
/// running process away from its data.
#[cfg(any(target_os = "macos", test))]
fn remembered_app_dir(
    (xdg, legacy): (PathBuf, PathBuf),
    fresh_xdg: impl FnOnce(&Path) -> bool,
) -> PathBuf {
    type Chosen = std::collections::BTreeMap<(PathBuf, PathBuf), PathBuf>;
    static CHOSEN: std::sync::Mutex<Chosen> = std::sync::Mutex::new(Chosen::new());

    let mut chosen = CHOSEN.lock().unwrap_or_else(|error| error.into_inner());
    let dir = chosen
        .entry((xdg.clone(), legacy.clone()))
        .or_insert_with(|| resolve_app_dir_with_fallback(xdg, legacy, fresh_xdg));
    dir.clone()
}

/// Call once the log is open: the app dir is chosen before that.
pub fn warn_about_second_app_dir() {
    #[cfg(target_os = "macos")]
    if let Some((xdg, legacy)) = macos_app_dirs(APP_DIR_NAME_XDG, APP_DIR_NAME_OTHER) {
        if holds_install(&xdg) && holds_install(&legacy) && !same_dir(&xdg, &legacy) {
            tracing::warn!(
                target: "session.storage",
                "Both {} and {} hold AoE data or can't be read. This process uses {}; keep only the one with your sessions.",
                xdg.display(),
                legacy.display(),
                get_app_dir_path().unwrap_or(xdg.clone()).display()
            );
        }
    }
}

pub fn get_app_dir() -> Result<PathBuf> {
    let dir = get_app_dir_path()?;
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o755);
        }
        builder.create(&dir)?;
    }
    Ok(dir)
}

/// Whether the app data dir already exists, **without** creating it (unlike
/// [`get_app_dir`], which auto-creates). Lets side-effect-sensitive callers
/// probe install state cheaply: the per-command telemetry recorder uses it to
/// stay a true no-op for app-data-free commands (`aoe completion`, `aoe init`,
/// ...) on an install that is not opted in, so those commands keep working in
/// read-only / sandboxed (e.g. Nix) environments without materializing the dir.
pub fn app_dir_exists() -> bool {
    get_app_dir_path().map(|p| p.exists()).unwrap_or(false)
}

static GIVEN_APP_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Makes this process use `dir`: a runner stays with the Daemon that started it, also when it
/// would choose another dir by now. Call before anything asks for the app dir.
pub fn use_app_dir(dir: PathBuf) {
    let _ = GIVEN_APP_DIR.set(dir);
}

pub(crate) fn get_app_dir_path() -> Result<PathBuf> {
    if let Some(dir) = GIVEN_APP_DIR.get() {
        return Ok(dir.clone());
    }

    #[cfg(target_os = "linux")]
    let dir = xdg_config_base()?.join(APP_DIR_NAME_XDG);

    #[cfg(target_os = "macos")]
    let dir = remembered_app_dir(
        macos_app_dirs(APP_DIR_NAME_XDG, APP_DIR_NAME_OTHER)
            .ok_or_else(|| anyhow::anyhow!("Cannot find home directory"))?,
        starts_fresh_in_xdg,
    );

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let dir = dirs::home_dir()
        .ok_or_else(|| anyhow::anyhow!("Cannot find home directory"))?
        .join(APP_DIR_NAME_OTHER);

    Ok(dir)
}

/// Detect the first-launch case where a debug build is being run on a
/// machine that has populated release-build state in `~/.agent-of-empires`
/// but no dev-build state yet. Returns the (release_dir, dev_dir) pair so
/// callers can surface the paths in a one-time warning.
///
/// Self-extinguishing by design: once `get_app_dir` creates the dev dir on
/// any subsequent call, this returns `None` and the warning stops. No flag
/// file, no config state, no dismissal logic; the directory topology IS
/// the state.
///
/// Returns `None` on release builds (the dev/release split doesn't apply),
/// when the release dir is absent or empty (user has no prior state to
/// "lose visibility of"), or when the dev dir already exists.
pub fn debug_namespace_drift() -> Option<(PathBuf, PathBuf)> {
    if !cfg!(debug_assertions) {
        return None;
    }

    #[cfg(target_os = "linux")]
    let release_dir = xdg_config_base().ok()?.join("agent-of-empires");
    #[cfg(target_os = "macos")]
    let release_dir = macos_app_dir("agent-of-empires", ".agent-of-empires")?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let release_dir = dirs::home_dir()?.join(".agent-of-empires");

    #[cfg(target_os = "linux")]
    let dev_dir = xdg_config_base().ok()?.join(APP_DIR_NAME_XDG);
    #[cfg(target_os = "macos")]
    let dev_dir = macos_app_dir(APP_DIR_NAME_XDG, APP_DIR_NAME_OTHER)?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let dev_dir = dirs::home_dir()?.join(APP_DIR_NAME_OTHER);

    let release_populated = fs::read_dir(&release_dir)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false);

    if release_populated && !dev_dir.exists() {
        Some((release_dir, dev_dir))
    } else {
        None
    }
}

/// The app dir of the *other* build namespace: the release dir from a debug
/// build, the dev dir from a release build.
///
/// Debug and release builds keep separate app dirs but share `$HOME`, and so
/// share the agent store roots under it. Anything that decides whether a store
/// is owned has to read both registries or it will call the other build's
/// sessions orphans. `None` when the paths cannot be resolved.
pub(crate) fn sibling_namespace_app_dir() -> Option<PathBuf> {
    let (xdg, other) = if cfg!(debug_assertions) {
        ("agent-of-empires", ".agent-of-empires")
    } else {
        ("agent-of-empires-dev", ".agent-of-empires-dev")
    };
    #[cfg(target_os = "linux")]
    {
        let _ = other;
        xdg_config_base().ok().map(|base| base.join(xdg))
    }
    #[cfg(target_os = "macos")]
    {
        macos_app_dir(xdg, other)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = xdg;
        dirs::home_dir().map(|home| home.join(other))
    }
}

/// Format the user-facing warning shown when `debug_namespace_drift()`
/// fires. Shared between the CLI stderr print and the TUI startup popup so
/// both surfaces say exactly the same thing.
pub fn format_debug_namespace_warning(release: &Path, dev: &Path) -> String {
    format!(
        "Debug builds now use an isolated app dir:\n  \
         {}\n\n\
         Your existing state in\n  \
         {}\n\
         is not visible to this build.\n\n\
         To migrate it, run:\n  \
         cp -r {} {}\n\n\
         Otherwise, do nothing — this notice will not repeat once the dev dir exists.\n\
         See docs/development.md for details.",
        dev.display(),
        release.display(),
        release.display(),
        dev.display(),
    )
}

pub fn get_profile_dir(profile: &str) -> Result<PathBuf> {
    let base = get_app_dir()?;
    let resolved;
    let profile_name = if profile.is_empty() {
        resolved = config::resolve_default_profile();
        resolved.as_str()
    } else {
        profile
    };
    let dir = base.join("profiles").join(profile_name);
    if !dir.exists() {
        // Only a name about to be created runs the strict grammar; an existing directory still
        // opens, so older malformed profiles stay listable and deletable.
        validate_new_profile_name(profile_name)?;
        fs::create_dir_all(&dir)?;
    }
    Ok(dir)
}

/// Explicit names resolve without creation; an empty name retains default-profile bootstrap.
pub fn get_profile_dir_path(profile: &str) -> Result<PathBuf> {
    let base = get_app_dir_path()?;
    let resolved;
    let profile_name = if profile.is_empty() {
        resolved = config::resolve_default_profile();
        resolved.as_str()
    } else {
        profile
    };
    Ok(base.join("profiles").join(profile_name))
}

/// Resolve the effective profile name for a read/reference operation.
///
/// Never creates a profile directory. An empty `profile` resolves through
/// [`config::resolve_default_profile`], including its bootstrap side effect
/// on a genuine first run with zero profiles (that's intentional: AoE always
/// needs somewhere to file sessions). An explicitly named profile, or a
/// configured default whose directory has since been deleted, is an error
/// rather than being silently revived on disk; only [`create_profile`] and
/// the CLI's session-creation path are allowed to birth a profile directory.
pub fn resolve_existing_profile(profile: &str) -> Result<String> {
    let name = if profile.is_empty() {
        config::resolve_default_profile()
    } else {
        profile.to_string()
    };
    validate_profile_name(&name)?;
    let dir = get_profile_dir_path(&name)?;
    if !dir.exists() {
        anyhow::bail!("Profile '{name}' does not exist. Create it with: aoe profile create {name}");
    }
    Ok(name)
}

pub fn list_profiles() -> Result<Vec<String>> {
    // Test-only failure injection: when set, the next call returns Err and the flag clears.
    #[cfg(test)]
    if FAIL_NEXT_LIST_PROFILES.swap(false, std::sync::atomic::Ordering::SeqCst) {
        anyhow::bail!("list_profiles failure injected for test");
    }
    let base = get_app_dir()?;
    let profiles_dir = base.join("profiles");

    if !profiles_dir.exists() {
        return Ok(vec![]);
    }

    list_profile_names_in(&profiles_dir)
}

/// Picker order keeps a profile named `default` last; resolution remains alphabetical.
pub fn profile_display_order(left: &str, right: &str) -> std::cmp::Ordering {
    (left == "default")
        .cmp(&(right == "default"))
        .then_with(|| left.cmp(right))
}

pub fn sort_profiles_for_display<T: AsRef<str>>(profiles: &mut [T]) {
    profiles.sort_by(|left, right| profile_display_order(left.as_ref(), right.as_ref()));
}

/// [`list_profiles`] in picker order, for surfaces a human chooses from.
/// Programmatic resolution keeps [`list_profiles`].
pub fn list_profiles_for_display() -> Result<Vec<String>> {
    let mut profiles = list_profiles()?;
    sort_profiles_for_display(&mut profiles);
    Ok(profiles)
}

/// Refuse an explicit `-p`/`--profile` naming a profile that does not exist
/// (#148), so a typo never reaches [`get_profile_dir`] and mints a stray
/// directory. The daemon create-session endpoint enforces the same check.
///
/// Passes without a directory check: an empty `profile` (default resolution
/// and bootstrap create downstream) and a first run with no profiles yet.
pub fn require_known_profile(profile: &str) -> Result<()> {
    if profile.is_empty() {
        return Ok(());
    }
    let known = list_profiles()?;
    if known.is_empty() || known.iter().any(|p| p == profile) {
        return Ok(());
    }
    // Escaped: arbitrary input headed for stderr and the log.
    let shown = profile.escape_debug();
    anyhow::bail!(
        "Profile '{shown}' does not exist. Create it explicitly with \
         `aoe profile create {shown}`; a bare -p/--profile will not mint one \
         (guards against stray profiles from typos or session titles). \
         Run `aoe profile list` to see existing profiles."
    );
}

#[cfg(test)]
pub(crate) static FAIL_NEXT_LIST_PROFILES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// RAII guard for the `FAIL_NEXT_LIST_PROFILES` test seam. `new` sets
/// the flag; `drop` clears it unconditionally so a panic between set
/// and the next `list_profiles` call does not leak the seam into a
/// subsequent test that picks up the stale `true` value.
#[cfg(test)]
pub(crate) struct FailNextListProfilesGuard;

#[cfg(test)]
impl FailNextListProfilesGuard {
    pub fn new() -> Self {
        FAIL_NEXT_LIST_PROFILES.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

#[cfg(test)]
impl Drop for FailNextListProfilesGuard {
    fn drop(&mut self) {
        FAIL_NEXT_LIST_PROFILES.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Enumerate profile directory names in `profiles_dir`, skipping symlinks.
/// Symlinks are aliases used by the `cs`/`cxa` account-switcher (e.g.
/// `forit-work -> default`) so multiple Claude account names share a single
/// profile directory; without the skip, every alias renders as a duplicate
/// profile and the session list multiplies (the original "three of every
/// folder" symptom). Extracted from `list_profiles` so tests can drive it
/// against a tempdir.
pub(crate) fn list_profile_names_in(profiles_dir: &std::path::Path) -> Result<Vec<String>> {
    let mut profiles = Vec::new();
    for entry in fs::read_dir(profiles_dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if let Some(name) = entry.file_name().to_str() {
                profiles.push(name.to_string());
            }
        }
    }
    // Resolution input: `resolve_default_profile` takes the first entry, so
    // this stays plain. Picker order lives in `sort_profiles_for_display`.
    profiles.sort();
    Ok(profiles)
}

#[cfg(test)]
mod profile_listing_tests {
    //! Regression tests for the "three of every folder" bug (2026-04-25).
    //!
    //! The `cs`/`cxa` account-switcher creates `~/.agent-of-empires/profiles/<name>`
    //! as a symlink to `default` so multiple Claude account names share a
    //! single AOE profile directory. Before the fix, `list_profiles()` used
    //! `entry.path().is_dir()` which follows symlinks, so each alias was
    //! enumerated as a separate profile and the all-profiles session list
    //! rendered the same data N times.
    //!
    //! These tests pin the skip-symlink behavior so a future refactor that
    //! "simplifies" the file-type check fails CI instead of silently
    //! re-introducing the duplication.
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn list_profile_names_lists_real_dirs_in_plain_order() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let dir = tmp.path();
        for name in ["default", "alpha", "personal", "zeta"] {
            fs::create_dir(dir.join(name)).unwrap();
        }
        // The cs/cxa pattern: aliases are symlinks pointing at `default`.
        symlink("default", dir.join("forit-work")).unwrap();
        symlink("default", dir.join("wma-work")).unwrap();
        fs::write(dir.join("README"), "ignore me").unwrap();

        // Symlinked aliases would duplicate the linked profile's sessions (the
        // three-of-every-folder bug); "default" sorts like any other name here
        // because resolution takes the first entry.
        let names = list_profile_names_in(dir).expect("list");
        assert_eq!(names, ["alpha", "default", "personal", "zeta"]);
    }

    #[test]
    fn sort_profiles_for_display_sinks_default_to_last() {
        let mut names: Vec<String> = ["zeta", "default", "beta", "alpha"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        sort_profiles_for_display(&mut names);
        assert_eq!(
            names,
            vec![
                "alpha".to_string(),
                "beta".to_string(),
                "zeta".to_string(),
                "default".to_string(),
            ],
            "default must sort last; all other profiles stay alphabetical"
        );

        let mut plain: Vec<String> = ["b", "a"].iter().map(|s| s.to_string()).collect();
        sort_profiles_for_display(&mut plain);
        assert_eq!(plain, vec!["a".to_string(), "b".to_string()]);
        let mut lone = vec!["default".to_string()];
        sort_profiles_for_display(&mut lone);
        assert_eq!(lone, vec!["default".to_string()]);
    }
}

/// Validate `AOE_INSTANCE_ID` is safe as a single path component and
/// for shell interpolation. Allowlist `[A-Za-z0-9_-]`, max 64 bytes.
pub fn validate_instance_id(id: &str) -> Result<()> {
    if id.is_empty() {
        anyhow::bail!("AOE_INSTANCE_ID must not be empty");
    }
    if id.len() > 64 {
        anyhow::bail!("AOE_INSTANCE_ID too long ({} bytes, max 64)", id.len());
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        anyhow::bail!("AOE_INSTANCE_ID contains disallowed characters");
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ProfileNameError {
    Empty,
    Reserved,
    Separators,
    Component,
}

fn profile_name_error(name: &str) -> Option<ProfileNameError> {
    if name.is_empty() {
        return Some(ProfileNameError::Empty);
    }
    if name.eq_ignore_ascii_case("all") {
        return Some(ProfileNameError::Reserved);
    }
    if name.contains('\\') {
        return Some(ProfileNameError::Separators);
    }
    let mut components = Path::new(name).components();
    let first = components.next();
    if components.next().is_some() {
        return Some(ProfileNameError::Separators);
    }
    match first {
        Some(std::path::Component::Normal(component))
            if component == std::ffi::OsStr::new(name) =>
        {
            None
        }
        _ => Some(ProfileNameError::Component),
    }
}

pub fn valid_profile_name(name: &str) -> bool {
    profile_name_error(name).is_none()
}

/// Validate the local single-component selection grammar.
pub fn validate_profile_name(name: &str) -> Result<()> {
    match profile_name_error(name) {
        None => Ok(()),
        Some(ProfileNameError::Empty) => anyhow::bail!("Profile name cannot be empty"),
        Some(ProfileNameError::Reserved) => anyhow::bail!("Profile name 'all' is reserved"),
        Some(ProfileNameError::Separators) => {
            anyhow::bail!("Profile name cannot contain path separators")
        }
        Some(ProfileNameError::Component) => anyhow::bail!(
            "Profile name '{}' is not a valid single-component name",
            name
        ),
    }
}

/// Grammar for a profile about to be created: `[A-Za-z0-9_-]`, at most 64
/// characters, on top of the traversal guard in `validate_profile_name`.
///
/// It matches the daemon API's `validate_profile_name`, so a profile the CLI
/// creates is one the web UI can delete, rename or configure. Deletion keeps
/// the permissive guard so strays minted by older binaries stay removable.
fn validate_new_profile_name(name: &str) -> Result<()> {
    validate_profile_name(name)?;
    if name.len() > 64 {
        anyhow::bail!("Profile name is too long ({} chars; max 64)", name.len());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        // Escaped: arbitrary input headed for stderr and the log.
        anyhow::bail!(
            "Profile name '{}' has disallowed characters (allowed: A-Z a-z 0-9 _ -)",
            name.escape_debug()
        );
    }
    Ok(())
}

pub struct ProfileCatalogueTransaction {
    root: PathBuf,
    _storage: storage::StorageTransition,
    _identity: storage::StorageFlock,
    lifecycle: crate::daemon::lifecycle::Transaction,
}

// Configuration or launch publication can fail after the directory has moved.
pub struct ProfileRenameOutcome {
    pub directory_moved: bool,
    pub result: Result<()>,
}

impl ProfileCatalogueTransaction {
    fn acquire() -> Result<Self> {
        // Bounded on purpose: the daemon holds this lock for as long as a start
        // or stop takes, and the caller is the TUI key handler, so the full
        // minute would freeze the whole UI with nothing to show for it. The
        // message names the transition instead.
        Self::with_transaction(crate::daemon::lifecycle::Transaction::acquire_blocking_for(
            std::time::Duration::from_secs(2),
        )?)
    }

    // Native callers acquire namespace exclusion first.
    pub(crate) fn with_transaction(
        transaction: crate::daemon::lifecycle::Transaction,
    ) -> Result<Self> {
        let identity = storage::acquire_session_identity_lock()?;
        Self::with_locked_identity(transaction, identity)
    }

    pub fn with_locked_identity(
        transaction: crate::daemon::lifecycle::Transaction,
        identity: storage::StorageFlock,
    ) -> Result<Self> {
        let root = get_app_dir()?;
        let storage = storage::StorageTransition::acquire_exclusive(&root)?;
        Ok(Self {
            root,
            _storage: storage,
            _identity: identity,
            lifecycle: transaction,
        })
    }

    fn load_without_terminal_handoffs(&self, profile: &str) -> Result<Vec<Instance>> {
        crate::migrations::ensure_schema_supported()?;
        let storage = Storage::open_unwatched(profile)?;
        let (rows, _) = storage.load_complete_with_groups()?;
        anyhow::ensure!(rows.iter().all(|row| row.terminal_handoff.is_none()),
        "Profile '{}' has a pending terminal handoff; finish or explicitly recover it before renaming or deleting the profile", profile);
        Ok(rows)
    }
    /// The Profile an unset default resolves to now. Create and rename store it, so a new name
    /// that sorts first cannot take the default over (#7238).
    fn unset_default_to_keep(&self) -> Result<Option<String>> {
        if !Config::load()?.default_profile.is_empty() {
            return Ok(None);
        }
        Ok(list_profiles()?.into_iter().next())
    }

    pub fn create(&self, name: &str) -> Result<()> {
        validate_new_profile_name(name)?;
        let profiles = self.root.join("profiles");
        anyhow::ensure!(
            !profiles.join(name).try_exists()?,
            "Profile '{}' already exists",
            name
        );
        // Stored before the directory exists: it already resolves to this, so a failed write
        // leaves no Profile behind and a failed create changes nothing.
        if let Some(keep) = self.unset_default_to_keep()? {
            update_config(|config| {
                if config.default_profile.is_empty() {
                    config.default_profile = keep;
                }
            })?;
        }
        fs::create_dir_all(&profiles)?;
        fs::create_dir(profiles.join(name))
            .with_context(|| format!("Cannot create profile '{name}'"))
    }

    pub fn delete(&self, name: &str, replacement_default: Option<&str>) -> Result<String> {
        validate_profile_name(name)?;
        let profile_dir = self.root.join("profiles").join(name);
        anyhow::ensure!(profile_dir.exists(), "Profile '{}' does not exist", name);
        let remaining: Vec<_> = list_profiles()?
            .into_iter()
            .filter(|profile| profile != name)
            .collect();
        anyhow::ensure!(
            !remaining.is_empty(),
            "Cannot delete '{}': at least one profile must exist",
            name
        );
        let configured = Config::load()?.default_profile;
        let replacement = if let Some(requested) = replacement_default {
            anyhow::ensure!(
                remaining.iter().any(|profile| profile == requested),
                "Replacement default must be a remaining profile"
            );
            requested.to_owned()
        } else if remaining.contains(&configured) {
            configured
        } else {
            remaining[0].clone()
        };
        self.load_without_terminal_handoffs(name)?;
        purge_owners::ensure_profile_has_no_pending_purges(&self.root, name)?;
        let launches = crate::daemon::serve_launch::LaunchProfileUpdates::prepare(
            &self.lifecycle,
            name,
            &replacement,
        )?;
        fs::remove_dir_all(&profile_dir)?;
        crate::migrations::profile_gone(&self.root, name);
        update_config(|config| replacement.clone_into(&mut config.default_profile))?;
        launches.commit()?;
        Ok(replacement)
    }

    pub fn rename(&self, old_name: &str, new_name: &str) -> ProfileRenameOutcome {
        let mut directory_moved = false;
        let result = (|| {
            validate_profile_name(old_name)?;
            validate_new_profile_name(new_name)?;
            let old_dir = self.root.join("profiles").join(old_name);
            let new_dir = self.root.join("profiles").join(new_name);
            anyhow::ensure!(old_dir.exists(), "Profile '{}' does not exist", old_name);
            anyhow::ensure!(
                !new_dir.try_exists()?,
                "Profile '{}' already exists",
                new_name
            );
            let rows = self.load_without_terminal_handoffs(old_name)?;
            anyhow::ensure!(
                !rows.iter().any(|row| row.acp_establishment.as_ref().is_some_and(|authority| authority.unresolved())),
                "A session in profile '{}' has no confirmed conversation yet. Wait until it has started, or press Start fresh in the web dashboard, then rename the profile.",
                old_name
            );
            purge_owners::ensure_profile_has_no_pending_purges(&self.root, old_name)?;
            let keep = self.unset_default_to_keep()?;
            let launches = crate::daemon::serve_launch::LaunchProfileUpdates::prepare(
                &self.lifecycle,
                old_name,
                new_name,
            )?;
            crate::migrations::profile_renaming(&self.root, old_name, new_name)?;
            fs::rename(&old_dir, &new_dir)?;
            directory_moved = true;
            crate::migrations::profile_gone(&self.root, old_name);
            update_config(|config| {
                if let Some(keep) = keep.filter(|_| config.default_profile.is_empty()) {
                    config.default_profile = keep;
                }
                if config.default_profile == old_name {
                    new_name.clone_into(&mut config.default_profile);
                }
            })?;
            launches.commit()?;
            Ok(())
        })();
        ProfileRenameOutcome {
            directory_moved,
            result,
        }
    }

    pub fn set_default(&self, name: &str) -> Result<()> {
        validate_profile_name(name)?;
        anyhow::ensure!(
            list_profiles()?.iter().any(|profile| profile == name),
            "Profile '{}' does not exist",
            name
        );
        update_config(|config| config.default_profile = name.to_owned())
    }
}

pub fn create_profile(name: &str) -> Result<()> {
    ProfileCatalogueTransaction::acquire()?.create(name)
}

pub fn delete_profile(name: &str) -> Result<()> {
    ProfileCatalogueTransaction::acquire()?
        .delete(name, None)
        .map(|_| ())
}

/// Renaming can repair an old source name; the destination uses the create grammar.
pub fn rename_profile(old_name: &str, new_name: &str) -> Result<()> {
    ProfileCatalogueTransaction::acquire()?
        .rename(old_name, new_name)
        .result
}

pub fn set_default_profile(name: &str) -> Result<()> {
    ProfileCatalogueTransaction::acquire()?.set_default(name)
}

/// One file's probe result: either the parse errored out (per-key values fall
/// back to defaults), or it loaded but some keys were unrecognized and
/// silently dropped. The two are mutually exclusive per file: without
/// `deny_unknown_fields`, an unknown key never fails the load.
pub struct ConfigProbe {
    pub load_err: Option<String>,
    pub ignored_keys: Vec<String>,
}

/// Try to load a config file, and on success enumerate its unrecognized keys.
/// The two arms of `ConfigProbe` are always populated the same way; this
/// helper keeps the global and profile probes from drifting apart.
fn probe<T, E: std::fmt::Display>(
    load: impl FnOnce() -> Result<T, E>,
    ignored: impl FnOnce(&T) -> Vec<String>,
) -> ConfigProbe {
    match load() {
        Ok(cfg) => ConfigProbe {
            load_err: None,
            ignored_keys: ignored(&cfg),
        },
        Err(e) => ConfigProbe {
            load_err: Some(format!("{e:#}").trim_end().to_string()),
            ignored_keys: Vec::new(),
        },
    }
}

/// Probe the global `config.toml`: run the real `Config::load` and, if it
/// succeeded, run `serde_ignored` to enumerate any unknown struct fields at
/// any depth.
pub fn probe_global_config() -> ConfigProbe {
    probe(Config::load, |_| Config::config_ignored_keys())
}

/// Same shape as [`probe_global_config`] but for a profile's `config.toml`.
pub fn probe_profile_config(profile: &str) -> ConfigProbe {
    probe(
        || config::profile_config::load_profile_config(profile),
        config::profile_config::profile_config_ignored_keys,
    )
}

/// Human-readable path of the global `config.toml`, with a stable fallback so
/// the message reads sensibly when the app dir can't even be resolved.
pub fn config_path_display() -> String {
    config::config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "config.toml".to_string())
}

/// Which classes of probe finding a caller wants surfaced.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WarningClass {
    /// Parse failures and unrecognized keys.
    All,
    /// Unrecognized keys only. For paths where a tracing subscriber is already
    /// running: a parse failure reaches the operator through that sink, but
    /// ignored keys are collected nowhere else.
    IgnoredKeysOnly,
}

/// Format one probe result as a user-visible line, or `None` when the file is
/// clean (or failed to parse under [`WarningClass::IgnoredKeysOnly`], which
/// carries no ignored-key information anyway). `scope_label` is prefixed to
/// both messages (e.g. `"global config"`, `"profile config 'foo'"`).
fn format_probe(
    probe: &ConfigProbe,
    scope_label: &str,
    path_display: &str,
    class: WarningClass,
) -> Option<String> {
    if let Some(e) = probe.load_err.as_deref() {
        (class == WarningClass::All)
            .then(|| format!("Failed to load {scope_label} ({path_display}); using defaults.\n{e}"))
    } else if !probe.ignored_keys.is_empty() {
        Some(format!(
            "Unrecognized keys in {scope_label} ({path_display}) were ignored: {}",
            probe.ignored_keys.join(", ")
        ))
    } else {
        None
    }
}

/// Probe the global config and the active profile's config, formatting the
/// requested classes into one blank-line-separated message.
fn collect_startup_warnings(profile: &str, class: WarningClass) -> Option<String> {
    let mut messages: Vec<String> = Vec::new();

    if let Some(msg) = format_probe(
        &probe_global_config(),
        "global config",
        &config_path_display(),
        class,
    ) {
        messages.push(msg);
    }

    let effective = if profile.is_empty() {
        config::resolve_default_profile()
    } else {
        profile.to_string()
    };
    // Non-creating resolver: `get_profile_config_path` goes through the creating `get_profile_dir`,
    // so naming an unknown profile (`aoe list -p ghost`) would birth `profiles/ghost/` here, before
    // the command's own `resolve_existing_profile` gets to reject it.
    let profile_path_display = get_profile_dir_path(&effective)
        .map(|p| p.join("config.toml").display().to_string())
        .unwrap_or_else(|_| format!("profiles/{effective}/config.toml"));
    let profile_scope = format!("profile config '{effective}'");
    if let Some(msg) = format_probe(
        &probe_profile_config(&effective),
        &profile_scope,
        &profile_path_display,
        class,
    ) {
        messages.push(msg);
    }

    if messages.is_empty() {
        None
    } else {
        Some(messages.join("\n\n"))
    }
}

/// Probe the global config and the active profile's config at startup so the
/// TUI can show a single user-visible warning when either fails to parse OR
/// contains unrecognized keys. `tracing::warn!` calls inside the `_or_warn`
/// helpers are silently dropped in default TUI mode (no subscriber), so this
/// gives users a chance to see that their settings have been ignored without
/// needing `AGENT_OF_EMPIRES_DEBUG=1`.
pub fn collect_startup_config_warnings(profile: &str) -> Option<String> {
    collect_startup_warnings(profile, WarningClass::All)
}

/// Like [`collect_startup_config_warnings`], but only the unrecognized-keys
/// class. Used on paths where a tracing subscriber is already running
/// (`should_init` true, e.g. TUI startup or `serve --daemon-child`): parse
/// failures reach the operator through `tracing::warn!` from `_or_warn`
/// helpers, but ignored keys are collected only by this probe, so they must
/// still be surfaced on stderr even when tracing is up (#3228 CodeRabbit).
pub fn collect_startup_ignored_key_warnings(profile: &str) -> Option<String> {
    collect_startup_warnings(profile, WarningClass::IgnoredKeysOnly)
}

// ── TUI presence ────────────────────────────────────────────────────────────
//
// Each running TUI process drops a `<pid>` file under `tui-presence/` and
// refreshes its mtime on the heartbeat tick. This lets the footer surface
// "another instance is watching" when two `aoe` TUIs run at once (the launcher
// TUI isn't tmux-backed, so there's no tmux client list to read). A presence
// file is considered live while its mtime is fresh; stale ones (crash without
// cleanup) are swept on read.
//
// Push suppression deliberately uses a separate `tui-activity/` directory.
// A live TUI can sit unattended while an agent needs attention, so process
// liveness is not evidence that the user is looking at it. Activity files are
// touched only for real keyboard, paste, and mouse input.

const TUI_PRESENCE_DIR: &str = "tui-presence";
const TUI_ACTIVITY_DIR: &str = "tui-activity";

fn tui_dir(name: &str) -> Option<std::path::PathBuf> {
    get_app_dir().ok().map(|d| d.join(name))
}

fn own_tui_file(name: &str) -> Option<std::path::PathBuf> {
    tui_dir(name).map(|d| d.join(std::process::id().to_string()))
}

/// Write (or touch) this process's presence file so the push consumer knows
/// a TUI is running and other TUIs can count us. Called periodically from the
/// TUI event loop.
pub fn write_tui_heartbeat() {
    if let Some(dir) = tui_dir(TUI_PRESENCE_DIR) {
        _ = fs::create_dir_all(&dir);
        _ = fs::write(dir.join(std::process::id().to_string()), b"");
    }
}

/// Record real user input in this TUI. Push notification suppression reads
/// this separately from the process-liveness heartbeat, so an unattended TUI
/// cannot permanently silence a phone's notifications.
pub fn write_tui_activity() {
    if let Some(dir) = tui_dir(TUI_ACTIVITY_DIR) {
        _ = fs::create_dir_all(&dir);
        _ = fs::write(dir.join(std::process::id().to_string()), b"");
    }
}

/// Remove this process's presence file on TUI exit.
pub fn clear_tui_heartbeat() {
    if let Some(file) = own_tui_file(TUI_PRESENCE_DIR) {
        _ = fs::remove_file(file);
    }
    if let Some(file) = own_tui_file(TUI_ACTIVITY_DIR) {
        _ = fs::remove_file(file);
    }
}

/// Count TUI presence files whose mtime is fresh within `threshold`, sweeping
/// any stale entries left behind by crashed processes. Returns the number of
/// live TUIs (including this process, if its file is fresh).
pub fn count_active_tuis(threshold: Duration) -> usize {
    count_fresh_tui_files(TUI_PRESENCE_DIR, threshold)
}

fn count_fresh_tui_files(dir_name: &str, threshold: Duration) -> usize {
    let dir = match tui_dir(dir_name) {
        Some(d) => d,
        None => return 0,
    };
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    let mut live = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let fresh = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| t.elapsed().unwrap_or(Duration::MAX) < threshold)
            .unwrap_or(false);
        if fresh {
            live += 1;
        } else {
            _ = fs::remove_file(&path);
        }
    }
    live
}

/// Returns true if any TUI received real input within `threshold`. Used by the
/// push consumer to suppress notifications only while a user is interacting
/// with a TUI, rather than merely while a TUI process is alive.
pub fn is_tui_active(threshold: Duration) -> bool {
    count_fresh_tui_files(TUI_ACTIVITY_DIR, threshold) > 0
}

#[cfg(test)]
mod tests {
    use super::test_support::{isolate_app_dir, AppDirGuard};
    use super::*;

    fn app_dir(root: impl AsRef<Path>) -> PathBuf {
        let root = root.as_ref();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let dir = root.join(".config").join(APP_DIR_NAME_XDG);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let dir = root.join(APP_DIR_NAME_OTHER);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn app_dir_creation_does_not_introduce_group_writable_ancestors() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        const CHILD: &str = "AOE_TEST_APP_DIR_UMASK_CHILD";
        const CASES: [(&str, u32); 2] = [("002", 0o755), ("077", 0o700)];
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        if let Ok(mask) = std::env::var(CHILD) {
            let expected = CASES
                .iter()
                .find(|(value, _)| *value == mask.as_str())
                .unwrap()
                .1;
            let mask = libc::mode_t::from_str_radix(&mask, 8).unwrap();
            // This subprocess runs one test.
            unsafe { libc::umask(mask) };
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            let config = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
            get_app_dir().unwrap();
            for path in [
                home.join("nested"),
                config.clone(),
                config.join(APP_DIR_NAME_XDG),
            ] {
                assert_eq!(
                    fs::metadata(&path).unwrap().mode() & 0o777,
                    expected,
                    "{mask:o}: {}",
                    path.display()
                );
            }
            assert_eq!(fs::metadata(&home).unwrap().mode() & 0o777, 0o700);
            fs::set_permissions(&config, fs::Permissions::from_mode(0o775)).unwrap();
            get_app_dir().unwrap();
            assert_eq!(fs::metadata(&config).unwrap().mode() & 0o777, 0o775);
            fs::write(home.join("entered"), test).unwrap();
            return;
        }
        for (mask, _) in CASES {
            let home = tempfile::tempdir().unwrap();
            fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let config = home.path().join("nested/config");
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", test, "--nocapture", "--test-threads=1"])
                .env(CHILD, mask)
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", &config);
            let output = crate::process::run_with_timeout_process_group(
                &mut command,
                Duration::from_secs(60),
            )
            .unwrap()
            .expect("isolated umask test timed out");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                fs::read_to_string(home.path().join("entered")).unwrap(),
                test
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[serial_test::serial]
    fn xdg_config_base_uses_only_an_absolute_xdg_config_home() {
        let temp = tempfile::TempDir::new().unwrap();
        let _home = super::test_support::isolate_home(temp.path());
        let custom = temp.path().join("custom-xdg");
        let _xdg = super::test_support::EnvGuard::set(&[("XDG_CONFIG_HOME", &custom)]);

        assert_eq!(xdg_config_base().unwrap(), custom);
        // The global config path is derived from that base on both Linux and
        // macOS, so a dotfile manager sees a single location. See issue #1948.
        assert_eq!(get_app_dir_path().unwrap(), custom.join(APP_DIR_NAME_XDG));

        let _relative = super::test_support::EnvGuard::set(&[("XDG_CONFIG_HOME", "relative/path")]);
        assert_eq!(xdg_config_base().unwrap(), temp.path().join(".config"));
        let _unset = super::test_support::EnvGuard::unset(&["XDG_CONFIG_HOME"]);
        assert_eq!(xdg_config_base().unwrap(), temp.path().join(".config"));
    }

    /// Creates `dir` with these empty files.
    fn fill(dir: &Path, files: &[&str]) {
        fs::create_dir_all(dir).unwrap();
        for file in files {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
    }

    // The macOS rule (#1948), tested on every platform.
    #[test]
    fn the_app_dir_that_holds_an_install_wins() {
        let started: &[&str] = &[".schema_version", "state.toml", "serve.lock"];
        let sessions: &[&str] = &[".schema_version", "profiles/main/sessions.json"];
        let config: &[&str] = &["config.toml"];
        for (xdg_files, legacy_files, fresh_xdg, xdg_wins) in [
            (None, None, true, true),
            (None, None, false, false),
            (None, Some(started), true, false),
            (Some(started), Some(started), false, true),
            (Some(started), Some(sessions), true, false),
            // A person who keeps only the settings in `~/.config`, without and with an old dir.
            (Some(config), None, false, true),
            (Some(config), Some(started), false, true),
            (Some(config), Some(sessions), false, true),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let (xdg, legacy) = (tmp.path().join("xdg"), tmp.path().join("legacy"));
            for (dir, files) in [(&xdg, xdg_files), (&legacy, legacy_files)] {
                if let Some(files) = files {
                    fill(dir, files);
                }
            }
            let fresh = |_: &Path| {
                assert!(xdg_files.is_none() && legacy_files.is_none());
                fresh_xdg
            };
            assert_eq!(
                resolve_app_dir_with_fallback(xdg.clone(), legacy, fresh) == xdg,
                xdg_wins,
                "xdg {xdg_files:?}, legacy {legacy_files:?}, fresh_xdg {fresh_xdg}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_dir_that_cannot_be_read_counts_as_an_install() {
        for (link, target, holds) in [
            // Dotfiles that are not mounted yet.
            ("config.toml", "gone", true),
            // Reading a link to itself fails, also for root.
            ("profiles", "profiles", true),
            ("profiles/main/sessions.json", "sessions.json", true),
            // A file next to the profiles, such as `.DS_Store`.
            ("profiles/.DS_Store", "/dev/null", false),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let link = tmp.path().join(link);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert_eq!(holds_install(tmp.path()), holds, "{link:?} -> {target}");
            // Below an unreadable `~/.config` there is nothing to use.
            assert!(!holds_install(&link.join("agent-of-empires")));
        }
    }

    #[test]
    fn a_call_with_another_home_does_not_take_the_app_dir_from_a_running_daemon() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (home, other_home) = (tmp.path().join("home"), tmp.path().join("other"));
        fs::create_dir_all(&other_home).unwrap();
        let xdg = home.join(".config/agent-of-empires");
        let legacy = home.join(".agent-of-empires");
        fill(&legacy, &["profiles/main/sessions.json"]);
        let daemon = || remembered_app_dir((xdg.clone(), legacy.clone()), |_| true);
        assert_eq!(daemon(), legacy);

        // The call inherits the user's `XDG_CONFIG_HOME` and finds no app dir at all.
        assert!(xdg_belongs_to(&xdg, &home, Some(&home)));
        let fresh_xdg = xdg_belongs_to(&xdg, &other_home, Some(&home));
        let other = other_home.join(".agent-of-empires");
        assert_eq!(
            resolve_app_dir_with_fallback(xdg.clone(), other.clone(), |_| fresh_xdg),
            other
        );

        // A version without this rule still creates the XDG dir, and then a session in it.
        fill(&xdg, &[".schema_version", "state.toml"]);
        assert_eq!(
            resolve_app_dir_with_fallback(xdg.clone(), legacy.clone(), |_| true),
            legacy
        );
        fill(&xdg, &["profiles/main/sessions.json"]);
        assert_eq!(daemon(), legacy);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[serial_test::serial]
    fn a_changed_home_alone_creates_no_app_dir_in_the_inherited_xdg_config_home() {
        let temp = tempfile::TempDir::new().unwrap();
        let (home, xdg) = (temp.path().join("home"), temp.path().join("xdg"));
        let _home = super::test_support::isolate_home(&home);
        let _xdg = super::test_support::EnvGuard::set(&[("XDG_CONFIG_HOME", &xdg)]);

        assert_eq!(get_app_dir().unwrap(), home.join(APP_DIR_NAME_OTHER));
        assert!(!xdg.exists());
    }

    #[test]
    #[serial_test::serial]
    fn test_tui_presence_counts_and_sweeps() {
        let temp = isolate_app_dir();
        let pdir = app_dir(&temp).join(TUI_PRESENCE_DIR);

        // Our own heartbeat counts as one live TUI.
        write_tui_heartbeat();
        assert_eq!(count_active_tuis(Duration::from_secs(30)), 1);
        assert!(
            !is_tui_active(Duration::from_secs(30)),
            "a live but untouched TUI must not suppress phone notifications"
        );

        write_tui_activity();
        assert!(is_tui_active(Duration::from_secs(30)));

        // A second instance's presence file bumps the count to two.
        fs::write(pdir.join("999999"), b"").unwrap();
        assert_eq!(count_active_tuis(Duration::from_secs(30)), 2);

        // A zero threshold makes every file stale; they're swept and the
        // directory is left empty.
        assert_eq!(count_active_tuis(Duration::ZERO), 0);
        assert_eq!(count_fresh_tui_files(TUI_ACTIVITY_DIR, Duration::ZERO), 0);
        assert!(!is_tui_active(Duration::from_secs(30)));
        assert_eq!(fs::read_dir(&pdir).unwrap().count(), 0);

        // Exit cleanup removes only our own file.
        write_tui_heartbeat();
        fs::write(pdir.join("999999"), b"").unwrap();
        clear_tui_heartbeat();
        assert_eq!(count_active_tuis(Duration::from_secs(30)), 1);
    }

    fn seed_configs(global: Option<&str>, profile: Option<&str>) -> AppDirGuard {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        if let Some(body) = global {
            fs::write(dir.join("config.toml"), body).unwrap();
        }
        if let Some(body) = profile {
            let profile_dir = dir.join("profiles").join("default");
            fs::create_dir_all(&profile_dir).unwrap();
            fs::write(profile_dir.join("config.toml"), body).unwrap();
        }
        temp
    }

    const BAD_TYPE: &str = "[sandbox]\nenabled_by_default = \"not-a-bool\"\n";
    const UNKNOWN_KEY: &str = "[sandbox]\nenabled_by_default = true\nprivildged = true\n";

    #[test]
    #[serial_test::serial]
    fn startup_config_warnings_report_parse_failures_and_unknown_keys() {
        let default_config = toml::to_string_pretty(&config::Config::default()).unwrap();
        // (case, global, profile, profile argument, fragments the warning must contain; none
        // means no warning)
        type Case<'a> = (
            &'static str,
            Option<&'a str>,
            Option<&'static str>,
            &'static str,
            &'static [&'static str],
        );
        let cases: &[Case] = &[
            ("no config", None, None, "", &[]),
            (
                "round-tripped defaults",
                Some(&default_config),
                Some("description = \"work\"\n[sandbox]\nenabled_by_default = true\n"),
                "default",
                &[],
            ),
            (
                "documented map keys",
                Some(
                    "[session]\n\
                     custom_agents = { myagent = \"true\" }\n\
                     [agents.claude.status_map]\n\
                     SessionStart = \"running\"\n\
                     [tools.lazygit]\n\
                     command = \"lazygit\"\n\
                     [plugins.\"aoe.web\"]\n\
                     enabled = true\n",
                ),
                None,
                "",
                &[],
            ),
            (
                "unparseable global",
                Some(BAD_TYPE),
                None,
                "",
                &["Failed to load global config", "config.toml"],
            ),
            (
                "unparseable profile",
                None,
                Some("[worktree]\nenabled = \"not-a-bool\"\n"),
                "default",
                &["Failed to load profile config 'default'"],
            ),
            (
                "unknown nested global key",
                Some(UNKNOWN_KEY),
                None,
                "",
                &["Unrecognized keys in global config", "sandbox.privildged"],
            ),
            (
                "unknown profile key",
                None,
                Some("[sandbox]\nprivildged = true\n"),
                "default",
                &[
                    "Unrecognized keys in profile config 'default'",
                    "sandbox.privildged",
                ],
            ),
            (
                "typo inside a documented map section",
                Some("[agents.claude]\nstatus_maap = { foo = \"bar\" }\n"),
                None,
                "",
                &["agents.claude.status_maap"],
            ),
        ];
        for (case, global, profile, arg, fragments) in cases {
            let _temp = seed_configs(*global, *profile);
            let warning = collect_startup_config_warnings(arg);
            if fragments.is_empty() {
                assert!(warning.is_none(), "{case}: got {warning:?}");
            }
            for fragment in *fragments {
                let warning = warning.as_deref().unwrap_or_default();
                assert!(warning.contains(fragment), "{case}: got {warning:?}");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_collect_startup_config_warnings_bad_profile() {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        let profile_dir = dir.join("profiles").join("default");
        fs::create_dir_all(&profile_dir).unwrap();
        fs::write(
            profile_dir.join("config.toml"),
            "[worktree]\nenabled = \"not-a-bool\"\n",
        )
        .unwrap();

        let warning = collect_startup_config_warnings("default").expect("expected a warning");
        assert!(warning.contains("Failed to load profile config 'default'"));
    }

    /// #3228 CodeRabbit follow-up: the ignored-keys-only variant is the
    /// path a subscribed run (TUI, foreground serve, or `AOE_LOG_LEVEL`
    /// set) uses so ignored keys are still surfaced without duplicating
    /// the parse-error line that `tracing::warn!` already reports. It
    /// must report unrecognized keys but NOT parse failures.
    #[test]
    #[serial_test::serial]
    fn test_collect_startup_ignored_key_warnings_reports_ignored_only() {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        fs::write(
            dir.join("config.toml"),
            "[sandbox]\nenabled_by_default = true\nprivildged = true\n",
        )
        .unwrap();

        let warning =
            collect_startup_ignored_key_warnings("").expect("ignored key must be reported");
        assert!(warning.contains("sandbox.privildged"));
        assert!(!warning.contains("Failed to load"));
    }

    /// #3228 CodeRabbit follow-up: a parse failure alone is *not* reported
    /// by the ignored-keys-only variant. `tracing::warn!` from
    /// `Config::load_or_warn` covers that class when a subscriber is up.
    #[test]
    #[serial_test::serial]
    fn test_collect_startup_ignored_key_warnings_silent_on_parse_failure() {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        fs::write(
            dir.join("config.toml"),
            "[sandbox]\nenabled_by_default = \"not-a-bool\"\n",
        )
        .unwrap();

        assert!(collect_startup_ignored_key_warnings("").is_none());
    }

    fn release_dir_in(root: impl AsRef<Path>) -> PathBuf {
        let root = root.as_ref();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let d = root.join(".config").join("agent-of-empires");
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let d = root.join(".agent-of-empires");
        d
    }

    #[test]
    #[serial_test::serial]
    fn test_drift_none_when_no_release_dir() {
        let _temp = isolate_app_dir();
        // Neither dir exists → no drift to flag.
        assert!(debug_namespace_drift().is_none());
    }

    #[test]
    #[serial_test::serial]
    fn test_drift_none_when_release_empty() {
        let temp = isolate_app_dir();
        let release = release_dir_in(&temp);
        fs::create_dir_all(&release).unwrap();
        // Release dir exists but has no content; user has no prior state
        // to lose visibility of, so don't nag them.
        assert!(debug_namespace_drift().is_none());
    }

    #[test]
    #[serial_test::serial]
    fn test_drift_fires_when_release_populated_and_dev_absent() {
        let temp = isolate_app_dir();
        let release = release_dir_in(&temp);
        fs::create_dir_all(release.join("profiles")).unwrap();

        let drift = debug_namespace_drift();
        // Only assert presence on debug builds; release builds compile this
        // function to `None`.
        if cfg!(debug_assertions) {
            let (r, d) = drift.expect("expected drift on debug build");
            assert_eq!(r, release);
            assert!(d.to_string_lossy().contains("-dev"));
        } else {
            assert!(drift.is_none());
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_drift_silent_once_dev_dir_exists() {
        let temp = isolate_app_dir();
        let release = release_dir_in(&temp);
        fs::create_dir_all(release.join("profiles")).unwrap();
        // Simulate "user has already run aoe once after the namespace
        // change" by creating the dev dir.
        let _dev = app_dir(&temp);
        assert!(debug_namespace_drift().is_none());
    }

    #[test]
    #[serial_test::serial]
    fn test_implicit_resolution_ignores_picker_order_on_mixed_registry() {
        // Sinking "default" in the picker must not move the implicit profile:
        // with `default` + `work` and no configured default, implicit commands
        // land on `default`, the first entry in plain order.
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        fs::create_dir_all(dir.join("profiles").join("default")).unwrap();
        fs::create_dir_all(dir.join("profiles").join("work")).unwrap();

        assert_eq!(
            list_profiles().unwrap(),
            vec!["default".to_string(), "work".to_string()],
            "list_profiles is the resolution input and stays plainly sorted"
        );
        assert_eq!(config::resolve_default_profile(), "default");
        assert_eq!(
            get_profile_dir("").unwrap(),
            dir.join("profiles").join("default")
        );
        assert_eq!(
            list_profiles_for_display().unwrap(),
            vec!["work".to_string(), "default".to_string()],
            "only the picker order sinks default"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[serial_test::serial]
    fn delete_profile_validates_names_but_removes_strays_and_keeps_the_last() {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        purge_owners::initialize(&dir).unwrap();
        let profiles = dir.join("profiles");
        let stray = "work 0123456789abcdef Some Title";
        fs::create_dir_all(profiles.join(stray)).unwrap();
        fs::create_dir_all(profiles.join("real")).unwrap();
        let bystander = dir.join("bystander");
        fs::create_dir_all(&bystander).unwrap();

        for malicious in ["..", "../bystander", "/etc", "a/b", "", "all"] {
            let err = delete_profile(malicious).expect_err(&format!(
                "delete_profile({malicious:?}) must fail validation"
            ));
            let msg = err.to_string();
            assert!(
                msg.contains("Profile name")
                    || msg.contains("cannot be empty")
                    || msg.contains("reserved")
                    || msg.contains("path separators"),
                "unexpected error for {malicious:?}: {msg}"
            );
        }
        assert!(bystander.exists(), "bystander directory must survive");

        delete_profile(stray).expect("a pre-existing spaced stray must be deletable");
        assert!(!profiles.join(stray).exists());

        let err = delete_profile("real").expect_err("deleting the last profile must fail");
        assert!(err.to_string().contains("at least one profile must exist"));
        assert!(profiles.join("real").exists());
    }

    #[test]
    #[serial_test::serial]
    fn create_or_rename_never_moves_the_default() {
        // (configured default, change, default after it)
        for (configured, change, expected) in [
            ("", ("aaa", None), "main"),
            ("", ("work", Some("aaa")), "main"),
            ("", ("main", Some("zz")), "zz"),
            ("work", ("aaa", None), "work"),
        ] {
            let temp = isolate_app_dir();
            let dir = app_dir(&temp);
            purge_owners::initialize(&dir).unwrap();
            for name in ["main", "work"] {
                fs::create_dir_all(dir.join("profiles").join(name)).unwrap();
            }
            if !configured.is_empty() {
                set_default_profile(configured).unwrap();
            }
            match change {
                (name, None) => create_profile(name).unwrap(),
                (old, Some(new)) => rename_profile(old, new).unwrap(),
            }
            assert_eq!(config::resolve_default_profile(), expected, "{change:?}");
            assert_eq!(load_config().unwrap().unwrap().default_profile, expected);
        }
    }

    #[test]
    #[serial_test::serial]
    fn create_leaves_no_profile_when_the_default_cannot_be_stored() {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        purge_owners::initialize(&dir).unwrap();
        fs::create_dir_all(dir.join("profiles/main")).unwrap();
        // Loading the config takes no lock; saving it cannot open a directory as its lock file.
        fs::create_dir(dir.join(config::CONFIG_LOCK_FILENAME)).unwrap();
        assert!(create_profile("aaa").is_err());
        assert!(!dir.join("profiles/aaa").exists());
    }

    #[test]
    #[serial_test::serial]
    fn create_of_a_taken_name_leaves_the_config_alone() {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        purge_owners::initialize(&dir).unwrap();
        fs::create_dir_all(dir.join("profiles/main")).unwrap();
        assert!(create_profile("main").is_err());
        assert_eq!(
            load_config().unwrap().unwrap_or_default().default_profile,
            ""
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_delete_profile_preserves_a_resolvable_default() {
        for (configured, replacement, expected) in [
            ("default", None, "alpha"),
            ("zeta", None, "zeta"),
            ("alpha", Some("zeta"), "zeta"),
        ] {
            let temp = isolate_app_dir();
            let dir = app_dir(&temp);
            purge_owners::initialize(&dir).unwrap();
            for name in ["default", "alpha", "zeta"] {
                fs::create_dir_all(dir.join("profiles").join(name)).unwrap();
            }
            set_default_profile(configured).unwrap();
            if let Some(replacement) = replacement {
                let transaction = ProfileCatalogueTransaction::acquire().unwrap();
                for invalid in ["default", "missing"] {
                    assert!(transaction.delete("default", Some(invalid)).is_err());
                    assert!(dir.join("profiles/default").is_dir());
                    assert_eq!(load_config().unwrap().unwrap().default_profile, configured);
                }
                transaction.delete("default", Some(replacement)).unwrap();
            } else {
                delete_profile("default").unwrap();
            }
            assert!(!dir.join("profiles/default").exists());
            assert_eq!(resolve_existing_profile("").unwrap(), expected);
            assert_eq!(load_config().unwrap().unwrap().default_profile, expected);
        }
    }

    #[test]
    #[serial_test::serial]
    fn profile_catalogue_retains_owner_registries_during_resource_cleanup() {
        for rename in [true, false] {
            let temp = isolate_app_dir();
            let dir = app_dir(&temp);
            purge_owners::initialize(&dir).unwrap();
            create_profile("source").unwrap();
            create_profile("keep").unwrap();
            let storage = Storage::new_unwatched("source").unwrap();
            storage
                .update(|rows, _| {
                    rows.push(Instance::new("owner", "/tmp/owned-resource"));
                    Ok(())
                })
                .unwrap();
            let identity = acquire_session_identity_lock().unwrap();
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                ready_tx.send(()).unwrap();
                let result = if rename {
                    rename_profile("source", "target")
                } else {
                    delete_profile("source")
                };
                done_tx.send(result).unwrap();
            });
            ready_rx.recv().unwrap();
            let premature = done_rx.recv_timeout(std::time::Duration::from_secs(2)).ok();
            let visible = fs::read(dir.join("profiles/source/sessions.json"));
            drop(identity);
            premature
                .unwrap_or_else(|| {
                    done_rx
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap()
                })
                .unwrap();
            worker.join().unwrap();
            let rows: Vec<Instance> = serde_json::from_slice(
                &visible.expect("catalogue mutation hid resource owners during cleanup"),
            )
            .unwrap();
            assert_eq!(rows[0].project_path, "/tmp/owned-resource");
            assert!(!dir.join("profiles/source").exists());
            assert_eq!(dir.join("profiles/target").exists(), rename);
        }
    }

    #[test]
    fn test_validate_profile_name_accepts_normal_names() {
        for name in ["work", "personal", "client-a", ".hidden", "1", "main"] {
            validate_profile_name(name)
                .unwrap_or_else(|e| panic!("expected {name:?} to validate: {e}"));
        }
    }

    #[test]
    fn test_validate_profile_name_rejects_traversal_and_separators() {
        for bad in ["", "..", ".", "/etc", "a/b", "a\\b", "all", "ALL"] {
            validate_profile_name(bad)
                .err()
                .unwrap_or_else(|| panic!("expected {bad:?} to be rejected"));
        }
    }

    #[test]
    fn test_validate_new_profile_name_accepts_typical_names() {
        for name in [
            "default",
            "work",
            "personal-main",
            "team_b",
            "main",
            "client-a",
            "1",
        ] {
            validate_new_profile_name(name)
                .unwrap_or_else(|e| panic!("expected {name:?} to pass create gate: {e}"));
        }
    }

    #[test]
    fn test_validate_new_profile_name_rejects_stray_shapes() {
        // The stray shape (`<profile> <16hex> <title>`, space-joined) plus
        // other junk must be rejected.
        for bad in [
            "work 0123456789abcdef Some Title",
            "ZZTEST spaced name",
            "has space",
            "tab\tname",
            "emoji\u{1f600}",
            "all",
            "..",
            "a/b",
            // Dots are outside the charset the daemon API enforces.
            ".hidden",
            "a.b",
        ] {
            validate_new_profile_name(bad)
                .err()
                .unwrap_or_else(|| panic!("expected create gate to reject {bad:?}"));
        }
        // 65 chars exceeds the length cap.
        let too_long = "a".repeat(65);
        validate_new_profile_name(&too_long).expect_err("65-char name must be rejected");
    }

    #[test]
    fn test_validate_new_profile_name_escapes_control_chars_in_error() {
        // A rejected name is echoed back escaped, never raw.
        let err = validate_new_profile_name("bad\u{1b}[31mname")
            .expect_err("control char must be rejected");
        let text = err.to_string();
        assert!(
            !text.contains('\u{1b}') && text.contains("\\u{1b}"),
            "expected only the escaped ESC in the error: {text:?}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[serial_test::serial]
    fn test_get_profile_dir_refuses_to_vivify_stray() {
        // A stray-shaped name must error and must not create a directory.
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        fs::create_dir_all(dir.join("profiles").join("work")).unwrap();

        let stray = "work 0123456789abcdef Some Title";
        let err = get_profile_dir(stray).expect_err("stray name must be refused");
        assert!(
            err.to_string().contains("disallowed characters")
                || err.to_string().contains("path separators"),
            "unexpected error: {err}"
        );
        assert!(
            !dir.join("profiles").join(stray).exists(),
            "stray profile dir must NOT have been created"
        );
        // A valid name on the same path still vivifies normally.
        let good = get_profile_dir("personal").expect("valid name must create dir");
        assert!(good.exists());
    }

    #[test]
    #[serial_test::serial]
    fn test_require_known_profile_rejects_unknown_when_registry_nonempty() {
        // An explicit -p naming an unknown profile is refused without
        // creating a directory (#148).
        let temp = isolate_app_dir();
        require_known_profile("main")
            .expect("first-run profile must be allowed when registry empty");
        let dir = app_dir(&temp);
        fs::create_dir_all(dir.join("profiles").join("work")).unwrap();

        let err =
            require_known_profile("ghost-profile").expect_err("unknown profile must be refused");
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );
        assert!(
            !dir.join("profiles").join("ghost-profile").exists(),
            "guard must not vivify the unknown profile"
        );

        // An existing profile and the empty (default) name both pass.
        require_known_profile("work").expect("existing profile must be allowed");
        require_known_profile("").expect("empty/default profile must be allowed");

        // The refusal echoes the name escaped, never raw.
        let err = require_known_profile("nope\u{1b}[31m")
            .expect_err("unknown profile with control chars must be refused");
        let text = err.to_string();
        assert!(
            !text.contains('\u{1b}') && text.contains("\\u{1b}"),
            "expected escaped ESC in the error: {text:?}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[serial_test::serial]
    fn rename_refuses_unresolved_acp_before_moving_the_inventory() {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        purge_owners::initialize(&dir).unwrap();
        create_profile("source").unwrap();
        let storage = Storage::new_unwatched("source").unwrap();
        let mut pending = Instance::new("pending", temp.path().to_str().unwrap());
        pending.runtime = View::Structured;
        pending.status = Status::Idle;
        storage
            .update(|rows, _| {
                rows.push(Instance::new("ordinary", temp.path().to_str().unwrap()));
                crate::acp::establishment::insert_created_instance(rows, &mut pending, &storage)
            })
            .unwrap();

        let error = rename_profile("source", "target").unwrap_err();
        assert!(error
            .to_string()
            .contains("has no confirmed conversation yet"));
        assert!(!dir.join("profiles/target").exists());
        let (rows, _) = Storage::open_unwatched("source")
            .unwrap()
            .load_complete_with_groups()
            .unwrap();
        assert_eq!(rows.len(), 2);
        let retained = rows.iter().find(|row| row.id == pending.id).unwrap();
        assert_eq!(retained.acp_establishment, pending.acp_establishment);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[serial_test::serial]
    fn rename_profile_gates_the_destination_but_repairs_a_stray_source() {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        purge_owners::initialize(&dir).unwrap();
        fs::create_dir_all(dir.join("profiles").join("real")).unwrap();

        let too_long = "a".repeat(65);
        for bad in [
            "has space",
            "emoji\u{1f600}",
            "all",
            "a.b",
            too_long.as_str(),
        ] {
            let err = rename_profile("real", bad)
                .err()
                .unwrap_or_else(|| panic!("expected rename to refuse destination {bad:?}"));
            let msg = err.to_string();
            assert!(
                msg.contains("disallowed characters")
                    || msg.contains("reserved")
                    || msg.contains("too long"),
                "unexpected error for {bad:?}: {msg}"
            );
            assert!(
                dir.join("profiles").join("real").exists(),
                "source must be untouched after refusing {bad:?}"
            );
            assert!(!dir.join("profiles").join(bad).exists());
        }

        let stray = "work 0123456789abcdef Some Title";
        fs::create_dir_all(dir.join("profiles").join(stray)).unwrap();
        rename_profile(stray, "work").expect("a spaced stray must be renameable");
        assert!(!dir.join("profiles").join(stray).exists());
        assert!(dir.join("profiles").join("work").exists());

        // Traversal on the source is still refused, and nothing is moved.
        fs::create_dir_all(dir.join("bystander")).unwrap();
        let err = rename_profile("../bystander", "escaped").expect_err("traversal source");
        assert!(err.to_string().contains("path separators"), "{err}");
        assert!(dir.join("bystander").exists());
        assert!(!dir.join("profiles").join("escaped").exists());
    }

    #[test]
    #[serial_test::serial]
    fn test_load_profile_config_does_not_create_dir_for_unknown_profile() {
        // Regression: previously `load_profile_config` flowed through
        // `get_profile_dir` which `create_dir_all`'d the profile dir as a
        // side effect of the read. That meant any GET against a profile
        // name that did not yet exist (the dashboard's mount-time settings
        // fetch fires before the profile list resolves) polluted
        // `profiles/` with a stub directory, and the stub then showed up
        // in subsequent GET /api/profiles responses. The read must stay
        // pure.
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        fs::create_dir_all(dir.join("profiles").join("real")).unwrap();
        let unknown_dir = dir.join("profiles").join("does-not-exist");
        assert!(!unknown_dir.exists());

        let cfg = crate::session::config::profile_config::load_profile_config("does-not-exist")
            .expect("loading config for an unknown profile must succeed with defaults");
        assert!(
            !crate::session::config::profile_config::profile_has_overrides(&cfg),
            "unknown profile must load to defaults",
        );
        assert!(
            !unknown_dir.exists(),
            "load_profile_config must not create profiles/<unknown>/ as a side effect",
        );
    }

    #[test]
    #[serial_test::serial]
    fn resolve_existing_profile_never_creates_a_profile_it_was_not_asked_to_bootstrap() {
        let temp = isolate_app_dir();
        let dir = app_dir(&temp);
        assert!(list_profiles().unwrap().is_empty());
        assert_eq!(
            resolve_existing_profile("").unwrap(),
            "main",
            "fresh install"
        );
        assert_eq!(list_profiles().unwrap(), vec!["main".to_string()]);

        let err = resolve_existing_profile("ghost").expect_err("unknown profile must error");
        let msg = err.to_string();
        assert!(msg.contains("does not exist"), "unexpected message: {msg}");
        assert!(
            msg.contains("aoe profile create"),
            "unexpected message: {msg}"
        );
        assert!(!dir.join("profiles").join("ghost").exists());

        create_profile("newly-created").unwrap();
        assert_eq!(
            resolve_existing_profile("newly-created").unwrap(),
            "newly-created"
        );

        fs::create_dir_all(dir.join("etc")).unwrap();
        let err =
            resolve_existing_profile("../etc").expect_err("path traversal name must be rejected");
        assert!(err.to_string().contains("path separators"), "{err}");

        fs::write(
            dir.join("config.toml"),
            r#"default_profile = "deleted-profile""#,
        )
        .unwrap();
        let err = resolve_existing_profile("").expect_err("stale default must error");
        assert!(err.to_string().contains("does not exist"));
        assert!(
            !dir.join("profiles").join("deleted-profile").exists(),
            "stale default_profile must not be silently revived on disk",
        );
    }

    #[test]
    fn validate_instance_id_allowlists_one_path_component() {
        for (id, ok) in [
            ("a3f7c2d1e4b89012", true),
            ("compact", true),
            ("nested_first", true),
            ("a-b-c", true),
            ("", false),
            ("..", false),
            (".", false),
            ("/etc", false),
            ("foo/bar", false),
            ("foo\\bar", false),
            ("foo\0bar", false),
            ("foo bar", false),
            ("x".repeat(65).as_str(), false),
        ] {
            assert_eq!(validate_instance_id(id).is_ok(), ok, "{id:?}");
        }

        // Errors must not echo input bytes (log injection).
        const SENTINEL: &str = "ZZ_unique_sentinel_aabbcc";
        for (bad, reason) in [
            (format!("{SENTINEL}/x"), "disallowed"),
            (format!("{SENTINEL}{}", "x".repeat(70)), "too long"),
        ] {
            let e = validate_instance_id(&bad).unwrap_err().to_string();
            assert!(e.contains(reason) && !e.contains(SENTINEL), "{e}");
        }
    }
}
