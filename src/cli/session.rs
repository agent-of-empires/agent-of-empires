//! `agent-of-empires session` subcommands implementation

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use serde::Serialize;

use crate::daemon::{
    ApiErrorCode, DaemonClient, DaemonClientError, RestartSessionBody, RestoreOutcome,
    RuntimeContents, RuntimeHealth, RuntimeInfo, SessionMutation, SessionResponse,
    UpdateArchiveBody, UpdateHiddenBody, UpdateSnoozeBody, RUNTIME_PROTOCOL_VERSION,
};
use crate::session::{is_terminated, Instance, Status, Storage};

#[derive(Subcommand)]
pub enum SessionCommands {
    /// Start a session's tmux process
    Start(SessionIdArgs),

    /// Stop session process
    Stop(SessionIdArgs),

    /// Restart session (or all sessions with `--all`)
    Restart(RestartArgs),

    /// Attach to session interactively
    Attach(SessionIdArgs),

    /// Show session details
    Show(ShowArgs),

    /// Block until a session's agent activity status matches one of the
    /// `--until` values. Exits 0 on a match, 124 on timeout (like
    /// `timeout(1)`), and 1 if the session stops. Tmux sessions only.
    Wait(WaitArgs),

    /// Rename a session
    Rename(RenameArgs),

    /// Move sessions to another profile. Sessions that look active when the
    /// command starts are refused; one that starts mid-batch can still move.
    /// Each keeps its title, group and worktree; the target profile's config
    /// applies from the next start.
    Move(super::session_move::MoveArgs),

    /// Edit a managed worktree session's workdir directory name (and,
    /// optionally, its git branch). Moves the worktree directory in place;
    /// the session must not be running. See #1723.
    SetWorktreeName(SetWorktreeNameArgs),

    /// Capture tmux pane output
    Capture(CaptureArgs),

    /// Auto-detect current session
    Current(CurrentArgs),

    /// Attach another repo to an existing session, creating a worktree for it
    /// and restarting the agent. Moving the session's working directory is
    /// refused while its resume target is a known conversation bound to that
    /// directory. Explicitly clear the resume target to start a new conversation
    /// after attaching. An implicitly preallocated ID is re-linked. See #3103.
    AddProject(AddProjectArgs),

    /// Set the resume target for a session; an agent whose exact native resume
    /// AoE cannot resolve is refused
    SetSessionId(SetSessionIdArgs),

    /// Set or clear the per-session diff base branch. The diff view
    /// compares the worktree against this ref instead of the
    /// auto-detected default. Useful when the PR target differs from
    /// the project default (stacked PRs, hotfix off `release/*`,
    /// renamed default branch). See #970.
    SetBase(SetBaseArgs),

    /// Snooze a session for a duration (temporary archive, auto wakes)
    Snooze(SnoozeArgs),

    /// Wake a snoozed session immediately
    Unsnooze(SessionIdArgs),

    /// Pin a session to the top of its header in the session list and the web
    /// dashboard, under every sort, with the sessions sharing its worktree. Pinning
    /// cancels archive, ignore and snooze; archiving, ignoring or snoozing it clears
    /// the pin.
    Pin(SessionIdArgs),

    /// Unpin a session
    Unpin(SessionIdArgs),

    /// Hide a session: move it to the Hidden section of the session list. It keeps
    /// running and taking sends but goes quiet, and using it does not unhide it. Hiding
    /// clears the pin; pinning clears the session's own hide, not its group's.
    Hide(SessionIdArgs),

    /// Unhide a session. One in a hidden group stays hidden until the group is unhidden.
    Unhide(SessionIdArgs),

    /// Archive a session: move it to the Archived section and tear down its
    /// tmux sessions. Worktree, branch, container preserved. `--no-kill`
    /// skips tmux teardown. See #1868.
    Archive(ArchiveArgs),

    /// Unarchive a session, returning it to its place in the list
    Unarchive(SessionIdArgs),

    /// Restore a trashed session, returning it to its prior bucket with its
    /// transcript and metadata intact. See #2489.
    Restore(SessionIdArgs),

    /// Import existing Claude Code sessions from disk. Scans the given
    /// path(s) (default: current directory) for Claude Code conversations
    /// whose working directory is at or under a path, and creates an AoE
    /// session for each: a terminal/tmux session that resumes the
    /// conversation with `claude --resume <id>` (default), or a
    /// structured-view session with `--structured`.
    Import(ImportArgs),

    /// List the sessions currently in the trash.
    ListTrash,

    /// Permanently purge every trashed session in the profile (irreversible).
    EmptyTrash,
}

#[derive(Args)]
pub struct ImportArgs {
    /// Directories to scan. Only Claude sessions whose recorded working
    /// directory is at or under one of these are imported. Defaults to the
    /// current directory. Cannot be combined with `--all`.
    pub paths: Vec<String>,

    /// Import every discoverable Claude session, ignoring the path filter.
    #[arg(long, conflicts_with = "paths")]
    pub all: bool,

    /// Import as structured-view sessions (rendered in the web dashboard and
    /// the structured TUI view) instead of terminal/tmux sessions. Structured
    /// sessions replay their transcript under `aoe serve`.
    #[arg(long)]
    pub structured: bool,

    /// Place imported sessions under this session group.
    #[arg(long)]
    pub group: Option<String>,

    /// Start terminal sessions immediately after importing (spawns the tmux
    /// pane running `claude --resume <id>`). Ignored for structured imports.
    #[arg(long)]
    pub launch: bool,

    /// List what would be imported without creating anything.
    #[arg(long)]
    pub dry_run: bool,

    /// Skip the confirmation prompt when importing more than one session.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

#[derive(Args)]
pub struct SnoozeArgs {
    /// Session ID or title
    pub identifier: String,

    /// Snooze duration in minutes; if omitted, the Daemon uses `session.snooze_duration_minutes`
    /// from the session's profile config (default 30)
    #[arg(long)]
    pub minutes: Option<u32>,
}

#[derive(Args)]
pub struct ArchiveArgs {
    /// Session ID or title
    pub identifier: String,

    /// Skip tmux teardown on archive.
    #[arg(long = "no-kill")]
    pub no_kill: bool,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum WaitStatus {
    Running,
    Waiting,
    Idle,
    Error,
}

impl From<WaitStatus> for Status {
    fn from(s: WaitStatus) -> Self {
        match s {
            WaitStatus::Running => Status::Running,
            WaitStatus::Waiting => Status::Waiting,
            WaitStatus::Idle => Status::Idle,
            WaitStatus::Error => Status::Error,
        }
    }
}

#[derive(Args)]
pub struct WaitArgs {
    /// Session ID or title
    pub identifier: String,

    /// Activity status to wait for; repeat to accept any of several
    #[arg(long, required = true)]
    pub until: Vec<WaitStatus>,

    /// Give up after this many milliseconds
    #[arg(long, default_value_t = 300_000)]
    pub timeout: u64,
}

#[derive(Args)]
pub struct SessionIdArgs {
    /// Session ID or title
    identifier: String,
}

#[derive(Args)]
pub struct RestartArgs {
    /// Session ID or title (required unless `--all` is passed)
    pub identifier: Option<String>,

    /// Restart every session in the active profile. Useful after
    /// `aoe update`, after editing `sandbox.environment`, after a
    /// Docker hiccup, or after changing a hook. Mutually exclusive
    /// with `identifier`. When run from an agent session, the caller is
    /// skipped so the command can finish.
    #[arg(long, conflicts_with = "identifier")]
    pub all: bool,

    /// Concurrency cap for `--all`. Restarting many sandboxed
    /// sessions in parallel pressures dockerd, so the default is
    /// intentionally modest. Ignored when `--all` is not set.
    #[arg(long, default_value_t = 3)]
    pub parallel: usize,

    /// Restart as this tool, through the Daemon. Swapping between tools that
    /// run the same agent under different `[session.agent_config_dir]`
    /// accounts keeps the conversation (Claude). Any other swap starts a
    /// fresh conversation. Use `aoe acp switch-account` to refuse instead.
    #[arg(long, conflicts_with = "all")]
    pub tool: Option<String>,

    /// Move the session to this existing profile while restarting, through
    /// the Daemon.
    #[arg(long, conflicts_with = "all")]
    pub to_profile: Option<String>,
    /// Explicitly reassert and restart the same qualified conversation.
    #[arg(long, conflicts_with_all = ["fresh", "all", "tool", "to_profile"])]
    pub same: bool,

    /// Explicitly abandon AoE restore intent without replaying prior input.
    #[arg(long, conflicts_with_all = ["same", "all", "tool", "to_profile"])]
    pub fresh: bool,
}

#[derive(Args)]
pub struct RenameArgs {
    /// Session ID or title (optional, auto-detects in tmux)
    identifier: Option<String>,

    /// New title for the session
    #[arg(short, long)]
    title: Option<String>,

    /// New group for the session (empty string to ungroup)
    #[arg(short, long)]
    group: Option<String>,

    /// When the session is tied (session.tie_workdir_to_name) and an
    /// aoe-managed worktree, also rename the underlying git branch to match.
    /// Off by default; ignored for untied / non-worktree sessions.
    #[arg(long)]
    rename_branch: bool,

    /// Rename the Git branch without moving the worktree directory
    #[arg(long, conflicts_with = "rename_branch")]
    branch: Option<String>,
}

#[derive(Args)]
pub struct SetWorktreeNameArgs {
    /// Session ID or title (optional, auto-detects in tmux)
    identifier: Option<String>,

    /// New workdir (worktree directory) name
    #[arg(long)]
    name: String,

    /// Also rename the underlying git branch to match the new name
    #[arg(long)]
    rename_branch: bool,
}

#[derive(Args)]
pub struct ShowArgs {
    /// Session ID or title (optional, auto-detects in tmux)
    pub(crate) identifier: Option<String>,

    /// Output as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

impl ShowArgs {
    pub(crate) fn identifier(&self) -> Option<&str> {
        self.identifier.as_deref()
    }
}

#[derive(Args)]
pub struct CaptureArgs {
    /// Session ID or title (auto-detects in tmux if omitted)
    identifier: Option<String>,

    /// Number of lines to capture
    #[arg(short = 'n', long, default_value = "50")]
    lines: usize,

    /// Strip ANSI escape codes
    #[arg(long)]
    strip_ansi: bool,

    /// Output as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct CurrentArgs {
    /// Just session name (for scripting)
    #[arg(short = 'q', long)]
    quiet: bool,

    /// Output as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct CaptureOutput {
    id: String,
    title: String,
    status: String,
    tool: String,
    content: String,
    lines: usize,
}

#[derive(Args)]
pub struct SetSessionIdArgs {
    /// Session ID or title
    identifier: String,
    /// Conversation to resume. An empty string requests a one-shot fresh
    /// start, which only a terminal session can take: a structured session
    /// keeps its ACP conversation and needs the native ID plus an explicit
    /// `--store`, for an agent that supports it (Claude Code does).
    session_id: String,
    /// Where the agent saved the conversation: its settings folder (for Claude,
    /// the one that contains `projects/`), or a Pi/OMP transcript file.
    #[arg(long)]
    store: Option<std::path::PathBuf>,
}

#[derive(Args)]
pub struct AddProjectArgs {
    /// Session ID or title
    pub identifier: String,
    /// Repo to attach: a path, or the name of a registered project
    /// (`aoe project list`).
    pub project: String,
    /// Check out a branch that already exists in the repo being attached
    /// instead of refusing. A same-named branch in another repo can hold
    /// unrelated commits, so this is off by default. When set, aoe records the
    /// branch as not its own and leaves it in place when the session is
    /// deleted.
    #[arg(long)]
    pub attach_existing_branch: bool,
}

#[derive(Args)]
pub struct SetBaseArgs {
    /// Session ID or title
    pub identifier: String,
    /// Branch ref to diff against (short name like `main` or
    /// remote-qualified like `upstream/main`). Required unless
    /// `--clear` is passed.
    pub branch: Option<String>,
    /// Clear the override and fall back to the recorded creation base,
    /// then the profile default, then the auto-detected base.
    #[arg(long, conflicts_with = "branch")]
    pub clear: bool,
    /// Workspace repo to set the base for, by directory name (as shown in
    /// the diff panel and `aoe list --json`). Required on a multi-repo
    /// workspace session, where each repo has its own base; omit it on a
    /// single-repo session.
    #[arg(long)]
    pub repo: Option<String>,
    /// Refuse the write unless the target's diff base generation equals this
    /// (shown by `aoe session show --json`). Without it the write is unconditional.
    #[arg(long)]
    pub expected_generation: Option<u64>,
}

#[tracing::instrument(target = "cli.session", skip_all, fields(profile = %profile))]
pub async fn run(profile: &str, command: SessionCommands) -> Result<()> {
    match command {
        SessionCommands::Start(args) => start_session(profile, args).await,
        SessionCommands::Stop(args) => stop_session(profile, args).await,
        SessionCommands::Restart(args) => restart_session_dispatch(profile, args).await,
        SessionCommands::Attach(args) => attach_session(profile, args).await,
        SessionCommands::Show(_) => bail!("internal error: runtime read reached local dispatch"),
        SessionCommands::Wait(args) => wait_session(profile, args).await,
        SessionCommands::Capture(args) => capture_session(profile, args).await,
        SessionCommands::Rename(args) => rename_session(profile, args).await,
        SessionCommands::Move(args) => super::session_move::run(profile, args).await,
        SessionCommands::SetWorktreeName(args) => set_worktree_name(profile, args).await,
        SessionCommands::Current(args) => current_session(args).await,
        SessionCommands::SetSessionId(args) => set_session_id(profile, args).await,
        SessionCommands::AddProject(args) => add_project(profile, args).await,
        SessionCommands::SetBase(args) => set_base(profile, args).await,
        SessionCommands::Snooze(args) => snooze_session(profile, args).await,
        SessionCommands::Unsnooze(args) => unsnooze_session(profile, args).await,
        SessionCommands::Pin(args) => set_pin(profile, args, true).await,
        SessionCommands::Unpin(args) => set_pin(profile, args, false).await,
        SessionCommands::Hide(args) => set_hidden(profile, &args.identifier, true).await,
        SessionCommands::Unhide(args) => set_hidden(profile, &args.identifier, false).await,
        SessionCommands::Archive(args) => archive_session(profile, args).await,
        SessionCommands::Unarchive(args) => unarchive_session(profile, args).await,
        SessionCommands::Restore(args) => restore_session(profile, args).await,
        SessionCommands::Import(args) => import_sessions(profile, args).await,
        SessionCommands::ListTrash => {
            bail!("internal error: runtime read reached local dispatch")
        }
        SessionCommands::EmptyTrash => empty_trash(profile).await,
    }
}

async fn set_pin(profile: &str, args: SessionIdArgs, pinned: bool) -> Result<()> {
    use crate::acp::client::{discovery::discover_env, HttpClient};
    use crate::cli::daemon_start::require_local_read_daemon;
    use crate::daemon::{
        DaemonClientError, RuntimeHealth, UpdatePinBody, RUNTIME_PROTOCOL_VERSION,
    };

    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = match discover_env() {
        Some(endpoint) => endpoint,
        None => require_local_read_daemon().await?,
    };
    let (client, info, baseline) = HttpClient::new(endpoint)?
        .runtime_mutation_client()
        .await
        .map_err(|error| anyhow::anyhow!("{}", super::terminal_text(&error.to_string())))?;
    anyhow::ensure!(
        info.protocol_version == RUNTIME_PROTOCOL_VERSION && info.health == RuntimeHealth::Healthy,
        "Daemon runtime is not ready"
    );
    let selector = args.identifier;
    let body = UpdatePinBody::Scoped {
        profile: profile.into(),
        selector,
        select_pinned: pinned,
    };
    let result = client.set_pin_by_selector(&body, &baseline).await;
    let outcome = match (result, body) {
        (Ok(outcome), _) => outcome,
        (Err(DaemonClientError::PinSelection(error)), UpdatePinBody::Scoped { selector, .. }) => {
            bail!("{}", error.display_for(&selector));
        }
        (
            Err(
                error @ (DaemonClientError::Transport
                | DaemonClientError::Timeout
                | DaemonClientError::UnixTransport
                | DaemonClientError::InvalidMutationReceipt
                | DaemonClientError::AuthenticatedDecode
                | DaemonClientError::Status {
                    status: reqwest::StatusCode::GATEWAY_TIMEOUT,
                    ..
                }
                | DaemonClientError::ResponseTooLarge { .. }),
            ),
            _,
        ) => {
            return Err(anyhow::Error::new(error).context(
                "Pin outcome may be unknown; check the session before running the command again",
            ));
        }
        (Err(error), _) => bail!("{}", super::terminal_text(&error.to_string())),
    };
    let verb = if pinned { "Pinned" } else { "Unpinned" };
    println!("{verb}: {}", super::terminal_text(&outcome.title));
    Ok(())
}

async fn archive_session(profile: &str, args: ArchiveArgs) -> Result<()> {
    set_archived(profile, &args.identifier, true, !args.no_kill, "Archived").await
}

async fn unarchive_session(profile: &str, args: SessionIdArgs) -> Result<()> {
    set_archived(profile, &args.identifier, false, false, "Unarchived").await
}

async fn set_archived(
    profile: &str,
    identifier: &str,
    archived: bool,
    kill_pane: bool,
    verb: &str,
) -> Result<()> {
    let mutation = SessionMutation::Archive(UpdateArchiveBody {
        archived,
        kill_pane,
    });
    let (daemon, info, row) = daemon_row(Some(profile), pick_by_identifier(identifier)).await?;
    daemon
        .mutate_session(&row.id, &mutation, &info.epoch)
        .await
        .map_err(|error| refusal(error, &row.id))?;
    println!("{verb}: {}", super::terminal_text(&row.title));
    Ok(())
}

async fn set_hidden(profile: &str, identifier: &str, hidden: bool) -> Result<()> {
    let mutation = SessionMutation::Hidden(UpdateHiddenBody { hidden });
    let (daemon, info, row) = daemon_row(Some(profile), pick_by_identifier(identifier)).await?;
    daemon
        .mutate_session(&row.id, &mutation, &info.epoch)
        .await
        .map_err(|error| refusal(error, &row.id))?;
    let verb = if hidden { "Hidden" } else { "Unhidden" };
    println!("{verb}: {}", super::terminal_text(&row.title));
    Ok(())
}

async fn restore_session(profile: &str, args: SessionIdArgs) -> Result<()> {
    let (daemon, info, row) =
        daemon_row(Some(profile), |rows| pick_trashed(rows, &args.identifier)).await?;
    let receipt = daemon
        .restore_session(&row.id, &info.epoch)
        .await
        .map_err(|error| restore_refusal(error, &row.id))?;
    println!("Restored: {}", super::terminal_text(&row.title));
    if let RestoreOutcome::Restored {
        warning: Some(warning),
    } = receipt.outcome
    {
        eprintln!("Warning: {}", super::terminal_text(&warning));
    }
    Ok(())
}

async fn empty_trash(profile: &str) -> Result<()> {
    use crate::daemon::{EmptyTrashBody, GroupSessionFailureCode, PurgeOutcome};

    let (client, epoch) = super::group::daemon_client().await?;
    let profile = if profile.is_empty() {
        client.default_profile().await?
    } else {
        profile.to_string()
    };
    let outcome = client
        .empty_trash(
            &EmptyTrashBody {
                profile: profile.clone(),
            },
            &epoch,
        )
        .await?
        .outcome;
    if outcome.sessions.is_empty() && outcome.failures.is_empty() {
        println!("Trash is empty.");
        return Ok(());
    }

    let mut removed = 0usize;
    let mut restored_after_teardown = 0usize;
    let mut being_restored_elsewhere = 0usize;
    for session in &outcome.sessions {
        match &session.outcome {
            PurgeOutcome::Deleted { cleanup_errors, .. } => {
                removed += 1;
                for err in cleanup_errors {
                    eprintln!("Warning ({}): {}", session.id, err);
                }
            }
            PurgeOutcome::Kept {
                teardown_started: true,
                ..
            } => restored_after_teardown += 1,
            PurgeOutcome::Kept { .. } => being_restored_elsewhere += 1,
        }
    }
    let count = |code: GroupSessionFailureCode| {
        outcome
            .failures
            .iter()
            .filter(|failure| failure.code == code)
            .count()
    };
    let kept_for_retry = count(GroupSessionFailureCode::PurgeFailed);
    let being_purged_elsewhere = count(GroupSessionFailureCode::Superseded);
    let busy = count(GroupSessionFailureCode::LifecycleBusy);

    if restored_after_teardown > 0 {
        eprintln!(
            "Warning: {restored_after_teardown} session(s) were restored mid-purge after teardown \
             began; kept the restored records, but their worktree, branch, container, or \
             transcript may already have been removed. Inspect and repair them."
        );
    }
    let mut parts = vec![format!("purged {removed} session(s)")];
    if kept_for_retry > 0 {
        parts.push(format!("kept {kept_for_retry} for retry"));
    }
    if being_restored_elsewhere > 0 {
        parts.push(format!(
            "{being_restored_elsewhere} being restored by another process"
        ));
    }
    if busy > 0 {
        parts.push(format!("skipped {busy} busy"));
    }
    if being_purged_elsewhere > 0 {
        parts.push(format!(
            "{being_purged_elsewhere} changed during purge, rerun to retry"
        ));
    }
    if restored_after_teardown > 0 {
        parts.push(format!("{restored_after_teardown} restored mid-purge"));
    }
    println!("Emptied trash: {} (profile '{profile}').", parts.join(", "));
    for failure in &outcome.failures {
        if failure.code == GroupSessionFailureCode::PurgeFailed {
            eprintln!("  Kept for retry: {} ({})", failure.id, failure.message);
        }
    }
    if busy > 0 {
        for failure in &outcome.failures {
            if failure.code == GroupSessionFailureCode::LifecycleBusy {
                eprintln!("  Busy: {} ({})", failure.id, failure.message);
            }
        }
        anyhow::bail!(
            "{busy} session(s) were skipped because another operation holds them; nothing changed \
             for those, retry once the operation finishes"
        );
    }
    Ok(())
}

async fn snooze_session(profile: &str, args: SnoozeArgs) -> Result<()> {
    if let Some(minutes) = args.minutes {
        crate::session::validate_snooze_duration(minutes as u64)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    let (daemon, info, row) =
        daemon_row(Some(profile), pick_by_identifier(&args.identifier)).await?;
    // Without `--minutes` the Daemon applies the session profile's default.
    let mutation = SessionMutation::Snooze(UpdateSnoozeBody {
        minutes: args.minutes,
        use_default: args.minutes.is_none(),
    });
    daemon
        .mutate_session(&row.id, &mutation, &info.epoch)
        .await
        .map_err(|error| refusal(error, &row.id))?;
    let title = super::terminal_text(&row.title);
    match args.minutes {
        Some(minutes) => println!("Snoozed for {minutes}m: {title}"),
        None => println!("Snoozed: {title}"),
    }
    Ok(())
}

async fn unsnooze_session(profile: &str, args: SessionIdArgs) -> Result<()> {
    let (daemon, info, row) =
        daemon_row(Some(profile), pick_by_identifier(&args.identifier)).await?;
    let mutation = SessionMutation::Snooze(UpdateSnoozeBody {
        minutes: None,
        use_default: false,
    });
    daemon
        .mutate_session(&row.id, &mutation, &info.epoch)
        .await
        .map_err(|error| refusal(error, &row.id))?;
    println!("Woke: {}", super::terminal_text(&row.title));
    Ok(())
}

/// Maps the Daemon refusals these commands can hit that carry no readable wording.
fn refusal(error: DaemonClientError, identifier: &str) -> anyhow::Error {
    match error {
        DaemonClientError::Status {
            code: Some(ApiErrorCode::SessionTrashed),
            ..
        } => anyhow::anyhow!(crate::session::StartBlocked::Trashed),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::SurfaceUnavailable),
            ..
        } => {
            let id = super::terminal_text(identifier);
            anyhow::anyhow!(
                "This Session runs in Structured view only and has no terminal. Open it in the \
                 Web dashboard, or run `aoe acp attach -- {}`. Nothing changed.",
                shell_words::quote(&id),
            )
        }
        DaemonClientError::Status {
            code: Some(ApiErrorCode::SessionArchived),
            ..
        } => anyhow::anyhow!(crate::session::StartBlocked::Archived),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::InvalidSnoozeDuration),
            ..
        } => anyhow::anyhow!(
            "session.snooze_duration_minutes could not be read from the profile config or is \
             outside 1..{}; fix the config or pass --minutes",
            crate::session::config::SNOOZE_MAX_MINUTES
        ),
        error => anyhow::anyhow!("{}", super::terminal_text(&error.to_string())),
    }
}

/// Names the worktree reason the Daemon's refusal body carries, when it is readable.
fn restore_refusal(error: DaemonClientError, identifier: &str) -> anyhow::Error {
    if let DaemonClientError::Status {
        code: Some(ApiErrorCode::WorktreeRestoreFailed),
        body,
        ..
    } = &error
    {
        let message = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|value| value["message"].as_str().map(str::to_owned));
        if let Some(message) = message {
            return anyhow::anyhow!("{}", super::terminal_text(&message));
        }
    }
    refusal(error, identifier)
}

async fn start_session(profile: &str, args: SessionIdArgs) -> Result<()> {
    use crate::acp::client::HttpClient;
    use crate::cli::daemon_start::require_config_daemon;
    use crate::daemon::{StartSessionBody, TerminalSize, TerminalStartOutcome};

    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = require_config_daemon()
        .await
        .map_err(|error| sanitize_start_error(error.into()))?;
    let local = endpoint.unix_path().is_some();
    let client = HttpClient::new(endpoint).map_err(|error| sanitize_start_error(error.into()))?;
    let daemon = client
        .daemon_client()
        .await
        .map_err(|error| sanitize_start_error(error.into()))?;
    let (daemon, info, row) =
        row_from_snapshot(daemon, Some(profile), pick_by_identifier(&args.identifier))
            .await
            .map_err(sanitize_start_error)?;
    anyhow::ensure!(
        info.cli_terminal_start,
        "Daemon does not support CLI Terminal start; upgrade it if needed, then run `aoe serve --restart` on the Daemon host, or restart its foreground process or service"
    );
    if local {
        verify_terminal_socket(info.tmux_socket.as_deref(), "started")?;
    }
    let size = crate::terminal::get_size().and_then(|(cols, rows)| {
        Some(TerminalSize {
            cols: std::num::NonZeroU16::new(cols)?,
            rows: std::num::NonZeroU16::new(rows)?,
        })
    });
    let receipt = daemon
        .start_terminal_session(
            &row.id,
            StartSessionBody {
                size,
                ..Default::default()
            },
            row.profile,
            &info.epoch,
        )
        .await
        .map_err(|error| start_refusal(error, &row.id))?;
    let title = super::terminal_text(&row.title);
    println!("✓ Started session: {title}");
    if let TerminalStartOutcome::AssociationReplaced {
        prior_session_id,
        resume_command,
    } = receipt.outcome
    {
        println!(
            "AoE replaced its association with conversation {}. The original transcript was not deleted.",
            super::terminal_text(&prior_session_id),
        );
        if let Some(command) = resume_command {
            println!(
                "Reopen it in the agent with `{}`.",
                super::terminal_text(&command)
            );
        }
    }
    Ok(())
}

fn sanitize_start_error(error: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("{}", super::terminal_text(&format!("{error:#}")))
}

fn start_refusal(error: DaemonClientError, id: &str) -> anyhow::Error {
    match error {
        DaemonClientError::Status {
            code: Some(ApiErrorCode::StaleTarget),
            ..
        } => anyhow::anyhow!("The selected Terminal session changed; nothing was started"),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::StartFailed | ApiErrorCode::BeforeStartHookFailed),
            ..
        } => refusal(error, id),
        DaemonClientError::Status { status, .. }
            if status.is_server_error()
                || status.is_redirection()
                || status == reqwest::StatusCode::REQUEST_TIMEOUT =>
        {
            unknown_start_outcome(error, id)
        }
        DaemonClientError::Transport
        | DaemonClientError::UnixTransport
        | DaemonClientError::Timeout
        | DaemonClientError::InvalidMutationReceipt
        | DaemonClientError::AuthenticatedDecode
        | DaemonClientError::Decode(_)
        | DaemonClientError::ResponseTooLarge { .. } => unknown_start_outcome(error, id),
        error => refusal(error, id),
    }
}

fn unknown_start_outcome(error: DaemonClientError, id: &str) -> anyhow::Error {
    sanitize_start_error(anyhow::Error::new(error)).context(format!(
        "Start outcome unconfirmed for session '{}'; pass its ID to `aoe session show` with the same Daemon and profile before retrying",
        super::terminal_text(id),
    ))
}

fn bail_if_acp(inst: &crate::session::Instance, verb: &str) -> Result<()> {
    if inst.is_structured() {
        bail!(
            "structured view sessions are managed by `aoe serve`; \
             cannot `aoe session {verb}` from the CLI.\n\
             The ACP worker is auto-spawned within ~2s of an structured-view session \
             while serve is running, or on next `aoe serve` startup.\n\
             To control an structured-view session, use the web dashboard or the REST API."
        );
    }
    Ok(())
}

async fn import_sessions(profile: &str, args: ImportArgs) -> Result<()> {
    use super::terminal_text;
    use crate::daemon::{ApplyMaintenancePlanBody, SessionImportPlanBody, TerminalSize};

    let (daemon, info) = super::maintenance_daemon("CLI session import", |info| {
        info.cli_session_import_per_target
    })
    .await?;
    anyhow::ensure!(
        info.local_owner,
        "Run session import on the Daemon host through its local Unix socket"
    );
    let absolute = |path: std::path::PathBuf| {
        if path.is_absolute() {
            Ok(path)
        } else {
            std::env::current_dir().map(|cwd| cwd.join(path))
        }
    };
    let roots = if args.all {
        None
    } else if args.paths.is_empty() {
        Some(vec![std::env::current_dir()?])
    } else {
        Some(
            args.paths
                .into_iter()
                .map(|path| absolute(path.into()))
                .collect::<std::io::Result<_>>()?,
        )
    };
    let store = absolute(
        crate::session::claude_import::claude_config_dir()
            .context("Cannot locate the Claude store; set CLAUDE_CONFIG_DIR")?,
    )?;
    let size = (args.launch && !args.structured)
        .then(crate::terminal::get_size)
        .flatten()
        .and_then(|(cols, rows)| {
            Some(TerminalSize {
                cols: std::num::NonZeroU16::new(cols)?,
                rows: std::num::NonZeroU16::new(rows)?,
            })
        });
    let request = SessionImportPlanBody {
        profile: (!profile.is_empty()).then(|| profile.into()),
        roots,
        claude_config_dir: store,
        structured: args.structured,
        group: args.group,
        prepare_apply: !args.dry_run,
        launch: args.launch,
        size,
    };
    let plan = daemon
        .plan_session_import(&request, &info.epoch)
        .await
        .map_err(super::maintenance_preview_error)?
        .outcome;

    println!(
        "Claude store: {}",
        terminal_text(&request.claude_config_dir.to_string_lossy())
    );
    let count = plan.candidates.len();
    if count == 0 {
        println!("No new Claude Code sessions to import.");
    } else {
        let kind = if args.structured {
            "structured"
        } else {
            "terminal"
        };
        println!("Found {count} Claude Code session(s) to import as {kind} sessions:");
        for row in &plan.candidates {
            let short = row.session_id.get(..8).unwrap_or(&row.session_id);
            let title = row.title.as_deref().unwrap_or("(no title)");
            println!(
                "  {}  {}  [{}]",
                terminal_text(short),
                terminal_text(title),
                terminal_text(&row.cwd)
            );
        }
    }
    if plan.already_imported > 0 {
        println!("  ({} already imported, skipped)", plan.already_imported);
    }
    if plan.missing_cwd > 0 {
        println!(
            "  ({} skipped: working directory no longer exists)",
            plan.missing_cwd
        );
    }
    if let Some(limit) = plan.limit {
        println!("  (capped at {limit}; narrow the path(s) to import the rest)");
    }
    if count == 0 {
        return Ok(());
    }
    if args.dry_run {
        println!("Dry run: nothing created.");
        return Ok(());
    }
    if count > 1 && !args.yes {
        use std::io::Write;
        print!("Import {count} session(s)? [y/N] ");
        std::io::stdout().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Aborted.");
            return Ok(());
        }
    }

    let plan_id = plan
        .plan_id
        .context("Daemon did not return an applicable import plan")?;
    let outcome = daemon
        .apply_session_import(&ApplyMaintenancePlanBody { plan_id }, &info.epoch)
        .await
        .map_err(|error| {
            if matches!(&error, DaemonClientError::Status { code: Some(ApiErrorCode::StaleTarget), .. }) {
                anyhow::anyhow!("Nothing was imported. This preview is no longer valid. Rerun the original import command with the same profile and arguments.")
            } else {
                super::maintenance_apply_error(error)
            }
        })?;
    for path in outcome.skipped_paths {
        eprintln!(
            "Skipping {}: its project path is missing or being purged",
            terminal_text(&path)
        );
    }
    println!("✓ Imported {} session(s).", outcome.created_ids.len());
    if outcome.reconciliation_required {
        use std::io::Write;
        println!("Imported Session IDs: {}", outcome.created_ids.join(", "));
        std::io::stdout().flush()?;
        bail!("The Sessions were saved, but the Daemon could not publish the updated state. Restore Daemon health and inspect these IDs before retrying or starting them.");
    }
    if args.structured {
        if args.launch {
            println!("Note: --launch is ignored for structured imports.");
        }
        println!(
            "Structured sessions replay their transcript on the next `aoe serve` \
             (auto-spawned within ~2s while serve is running)."
        );
    } else if args.launch && !outcome.created_ids.is_empty() {
        use std::io::Write;
        println!("Imported Session IDs: {}", outcome.created_ids.join(", "));
        std::io::stdout().flush()?;
        let mut selection = outcome.launch_selection.context(
            "Sessions were imported, but no launch selection was returned. Start them on the same Daemon.",
        )?;
        let targets = std::mem::take(&mut selection.targets);
        for target in targets {
            selection.targets.push(target);
            let launch = daemon
                .launch_session_import(&selection, &info.epoch)
                .await
                .map_err(super::maintenance_apply_error)
                .with_context(|| format!(
                    "Sessions were imported. Inspect Session {} on the same Daemon before retrying; later starts were not requested.",
                    terminal_text(&selection.targets[0].0)
                ))?
                .outcome;
            anyhow::ensure!(
                launch.id == selection.targets[0].0,
                "Start unconfirmed for {}; inspect this Session on the same Daemon before retrying. Later starts were not requested.",
                terminal_text(&selection.targets[0].0)
            );
            selection.targets.clear();
            if launch.unconfirmed {
                eprintln!(
                    "Warning: start unconfirmed for {} ({}); inspect this Session on the same Daemon before retrying",
                    terminal_text(&launch.title),
                    terminal_text(&launch.id),
                );
            } else if let Some(failure) = launch.failure {
                eprintln!(
                    "Warning: failed to start {}: {}",
                    terminal_text(&launch.title),
                    terminal_text(&failure)
                );
            } else {
                println!("✓ Started {}", terminal_text(&launch.title));
            }
            std::io::stdout().flush()?;
        }
    } else if !outcome.created_ids.is_empty() {
        println!("Start them with `aoe session start <id>` (or launch on import with --launch).");
    }
    Ok(())
}

async fn stop_session(profile: &str, args: SessionIdArgs) -> Result<()> {
    use crate::acp::client::HttpClient;
    use crate::cli::daemon_start::require_config_daemon;
    use crate::daemon::{StopTerminalBody, StopTerminalOutcome};

    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = require_config_daemon().await?;
    let local = endpoint.unix_path().is_some();
    let client = HttpClient::new(endpoint)?;
    let (daemon, info, row) = row_from_snapshot(
        client.daemon_client().await?,
        Some(profile),
        pick_by_identifier(&args.identifier),
    )
    .await?;
    anyhow::ensure!(
        row.view == crate::daemon::View::Terminal,
        "`aoe session stop` only stops Terminal sessions; use `aoe acp stop` for Structured sessions"
    );
    anyhow::ensure!(
        info.cli_terminal_stop,
        "Daemon does not support CLI Terminal stop; upgrade the Daemon"
    );
    if local {
        verify_terminal_socket(info.tmux_socket.as_deref(), "stopped")?;
    }
    let result = daemon
        .stop_terminal_session(
            &row.id,
            &StopTerminalBody {
                expected_profile: row.profile,
            },
            &info.epoch,
        )
        .await;
    let receipt = match result {
        Err(DaemonClientError::Status {
            code: Some(ApiErrorCode::StaleTarget),
            ..
        }) => {
            bail!("The selected Terminal session changed; nothing was stopped. Refresh and retry.")
        }
        Err(DaemonClientError::Status {
            code: Some(ApiErrorCode::OutcomeUnconfirmed),
            ..
        }) => bail!("Stop outcome unconfirmed. Check canonical state before retrying."),
        result => result?,
    };
    match receipt.outcome {
        StopTerminalOutcome::AlreadyStopped => {
            println!("Session already marked stopped: {}", row.title)
        }
        StopTerminalOutcome::Stopped => println!("✓ Stopped session: {}", row.title),
    }
    Ok(())
}

fn verify_terminal_socket(socket: Option<&str>, action: &str) -> Result<()> {
    let expected = std::path::Path::new(socket.context("The Daemon's tmux socket is unknown")?);
    let matches = crate::tmux::native_socket_locator().is_some_and(|local| {
        local == expected
            || local.canonicalize().is_ok_and(|local| {
                expected
                    .canonicalize()
                    .is_ok_and(|expected| local == expected)
            })
    });
    anyhow::ensure!(
        matches,
        "The CLI and Daemon use different tmux sockets or the CLI socket could not be verified; nothing was {action}"
    );
    Ok(())
}

async fn restart_session_dispatch(profile: &str, args: RestartArgs) -> Result<()> {
    if args.all {
        return restart_all_sessions(profile, args.parallel).await;
    }
    let identifier = args
        .identifier
        .ok_or_else(|| anyhow::anyhow!("session identifier required (or pass --all)"))?;
    if args.tool.is_some() || args.to_profile.is_some() {
        let body = crate::daemon::RestartSessionBody {
            size: crate::terminal::get_size().and_then(|(cols, rows)| {
                Some(crate::daemon::TerminalSize {
                    cols: std::num::NonZeroU16::new(cols)?,
                    rows: std::num::NonZeroU16::new(rows)?,
                })
            }),
            tool: args.tool,
            profile: args.to_profile,
            ..Default::default()
        };
        let row = restart_through_daemon(Some(profile), &identifier, body, |_| Ok(())).await?;
        println!("✓ Restarted session: {}", row.title);
        return Ok(());
    }
    let recovery = if args.same {
        Some(crate::session::SessionRecoveryAction::Same)
    } else if args.fresh {
        Some(crate::session::SessionRecoveryAction::Fresh)
    } else {
        None
    };
    if let Some(action) = recovery {
        return restart_session_recovery(profile, &identifier, action).await;
    }
    restart_current_session(profile, &identifier).await
}

/// Picks from the Daemon's rows after checking runtime readiness.
/// `profile` narrows the rows; `None` searches every profile.
pub(super) async fn daemon_row<R>(
    profile: Option<&str>,
    pick: impl FnOnce(&[SessionResponse]) -> Result<R>,
) -> Result<(DaemonClient, RuntimeInfo, R)> {
    let client =
        crate::acp::client::HttpClient::new(crate::cli::daemon_start::require_daemon().await?)?;
    row_from_snapshot(client.daemon_client().await?, profile, pick).await
}

/// Reads the row from a snapshot bound to the checked epoch, so a replaced Daemon fails the read.
async fn row_from_snapshot<R>(
    daemon: DaemonClient,
    profile: Option<&str>,
    pick: impl FnOnce(&[SessionResponse]) -> Result<R>,
) -> Result<(DaemonClient, RuntimeInfo, R)> {
    let info = daemon.runtime_info().await?;
    let (_, row) = snapshot_row(&daemon, &info, profile, pick).await?;
    Ok((daemon, info, row))
}

async fn snapshot_row<R>(
    daemon: &DaemonClient,
    info: &RuntimeInfo,
    profile: Option<&str>,
    pick: impl FnOnce(&[SessionResponse]) -> Result<R>,
) -> Result<(crate::daemon::RuntimeCursor, R)> {
    anyhow::ensure!(
        info.protocol_version == RUNTIME_PROTOCOL_VERSION && info.health == RuntimeHealth::Healthy,
        "Daemon runtime is not ready"
    );
    select_snapshot_row(daemon.runtime_snapshot(&info.epoch).await?, profile, pick)
}

fn select_snapshot_row<R>(
    snapshot: crate::daemon::RuntimeSnapshot,
    profile: Option<&str>,
    pick: impl FnOnce(&[SessionResponse]) -> Result<R>,
) -> Result<(crate::daemon::RuntimeCursor, R)> {
    let contents = snapshot.contents;
    let mut sessions = contents.sessions;
    if let Some(profile) = profile {
        let profile = runtime_profile(profile, &contents.default_profile, &contents.profiles)?;
        sessions.retain(|row| row.profile == profile);
    }
    let row = pick(&sessions)?;
    Ok((snapshot.cursor, row))
}

fn runtime_profile<'a>(
    profile: &'a str,
    default_profile: &'a str,
    profiles: &[crate::daemon::ProfileSnapshot],
) -> Result<&'a str> {
    if profile.is_empty() {
        Ok(default_profile)
    } else if profiles.iter().any(|entry| entry.name == profile) {
        Ok(profile)
    } else {
        bail!("Profile '{profile}' does not exist")
    }
}

fn pick_by_identifier(
    identifier: &str,
) -> impl FnOnce(&[SessionResponse]) -> Result<SessionResponse> + '_ {
    move |rows| Ok(super::resolve_session(identifier, rows)?.clone())
}

/// Restore only sees trashed rows, so a live session with the same title cannot shadow one.
fn pick_trashed(rows: &[SessionResponse], identifier: &str) -> Result<SessionResponse> {
    let trashed: Vec<_> = rows
        .iter()
        .filter(|row| row.trashed_at.is_some())
        .cloned()
        .collect();
    super::resolve_session(identifier, &trashed)
        .cloned()
        .map_err(|_| anyhow::anyhow!("No trashed session matching '{identifier}'"))
}

/// Restart through the Daemon's epoch-checked route, the only path that can swap the tool.
pub(super) async fn restart_through_daemon(
    profile: Option<&str>,
    identifier: &str,
    body: RestartSessionBody,
    check: impl FnOnce(&SessionResponse) -> Result<()>,
) -> Result<SessionResponse> {
    let (daemon, info, row) = daemon_row(profile, |rows| {
        let row = pick_by_identifier(identifier)(rows)?;
        check(&row)?;
        Ok(row)
    })
    .await?;
    daemon.restart_session(&row.id, &body, &info.epoch).await?;
    Ok(row)
}
async fn restart_session_recovery(
    profile: &str,
    identifier: &str,
    action: crate::session::SessionRecoveryAction,
) -> Result<()> {
    let (client, info, selected) =
        daemon_row(Some(profile), pick_by_identifier(identifier)).await?;
    let recovery = selected.recovery.as_ref().context(
        "Recovery availability is unknown; inspect the session and reconnect to its daemon",
    )?;
    let allowed = match action {
        crate::session::SessionRecoveryAction::Same => recovery.actions.restart_same,
        crate::session::SessionRecoveryAction::Fresh => recovery.actions.fresh,
    };
    anyhow::ensure!(allowed, "{}", super::terminal_text(&recovery.guidance));
    let body = crate::daemon::RestartSessionBody {
        recovery: Some(crate::session::SessionRecoveryRequest {
            action,
            expected: recovery.expected.clone(),
        }),
        ..Default::default()
    };
    let receipt = client
        .restart_session(&selected.id, &body, &info.epoch)
        .await?;
    let effect = match action {
        crate::session::SessionRecoveryAction::Same => "Same-conversation restart",
        crate::session::SessionRecoveryAction::Fresh => "Launch without AoE restore flags",
    };
    println!(
        "{effect} committed: {} (generation {})",
        super::terminal_text(&selected.title),
        receipt.outcome.lifecycle_generation
    );
    Ok(())
}

async fn restart_all_sessions(profile: &str, parallel: usize) -> Result<()> {
    use crate::acp::client::HttpClient;
    use crate::daemon::{
        ManagedResumeCause, RestartAllBody, RestartAllCaller, RestartAllTargetOutcome,
    };

    let invalid_caller = || {
        anyhow::anyhow!(
            "Could not determine the current tmux session on the Daemon's tmux server; run `session restart --all` from that server or outside tmux"
        )
    };
    let caller = match (std::env::var("TMUX"), std::env::var("TMUX_PANE")) {
        (Err(std::env::VarError::NotPresent), Err(std::env::VarError::NotPresent)) => None,
        (Ok(context), Ok(pane)) if !context.is_empty() && !pane.is_empty() => {
            Some(RestartAllCaller { context, pane })
        }
        _ => return Err(invalid_caller()),
    };
    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = crate::cli::daemon_start::require_config_daemon().await?;
    anyhow::ensure!(
        caller.is_none() || endpoint.unix_path().is_some(),
        "`session restart --all` from tmux requires the local Daemon; run outside tmux for a remote Daemon"
    );
    let daemon = HttpClient::new(endpoint)?.daemon_client().await?;
    let info = daemon.runtime_info().await?;
    anyhow::ensure!(
        info.protocol_version == RUNTIME_PROTOCOL_VERSION && info.health == RuntimeHealth::Healthy,
        "Daemon runtime is not ready"
    );
    anyhow::ensure!(
        info.cli_terminal_restart_all,
        "Daemon does not support Terminal batch restart; upgrade it and restart it on the Daemon host"
    );
    let body = RestartAllBody {
        profile: (!profile.is_empty()).then(|| profile.to_owned()),
        parallel,
        caller,
        size: crate::terminal::get_size().and_then(|(cols, rows)| {
            Some(crate::daemon::TerminalSize {
                cols: std::num::NonZeroU16::new(cols)?,
                rows: std::num::NonZeroU16::new(rows)?,
            })
        }),
    };
    const INSPECT: &str = "Inspect the same Daemon and profile before retrying";
    let outcome = daemon
        .restart_all(&body, &info.epoch)
        .await
        .map_err(|error| {
            use reqwest::StatusCode;
            match &error {
                DaemonClientError::Status {
                    status: StatusCode::BAD_REQUEST,
                    ..
                } if body.caller.is_some() => invalid_caller(),
                DaemonClientError::Status {
                    code:
                        Some(
                            ApiErrorCode::LifecycleLocked
                            | ApiErrorCode::RuntimeEpochMismatch
                            | ApiErrorCode::ProfileNotFound,
                        ),
                    ..
                }
                | DaemonClientError::Status {
                    status: StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
                    ..
                } => refusal(error, profile),
                _ => refusal(error, profile)
                    .context(format!("Restart batch outcome unconfirmed. {INSPECT}")),
            }
        })?
        .outcome;

    if let Some(caller) = &outcome.skipped_caller {
        println!(
            "Skipping current session '{}' so `restart --all` can finish.",
            super::terminal_text(caller)
        );
    }
    let profile = super::terminal_text(&outcome.profile);
    if outcome.targets.is_empty() {
        if outcome.skipped_caller.is_some() {
            println!("No other sessions to restart in profile '{profile}'.");
        } else {
            println!("No sessions to restart in profile '{profile}'.");
        }
        return Ok(());
    }

    use RestartAllTargetOutcome::*;
    let successes = outcome
        .targets
        .iter()
        .filter(|target| matches!(target.outcome, Restarted { .. }))
        .count();
    println!(
        "✓ Restarted {successes}/{} sessions:",
        outcome.targets.len()
    );
    let mut failures = 0;
    for target in outcome.targets {
        let title = super::terminal_text(&target.title);
        match target.outcome {
            Restarted { .. } => println!("  · {title}"),
            Skipped => println!("⏭ {title}: skipped; session changed before restart"),
            Failed {
                code,
                resume_session_id,
            } => {
                failures += 1;
                if code == "resume_failed" {
                    let session = resume_session_id
                        .map(|sid| format!(" for sid {}", super::terminal_text(&sid)))
                        .unwrap_or_default();
                    println!("✗ {title}: resume failed{session}; preserved for explicit retry");
                } else if code == "lifecycle_locked" {
                    println!("✗ {title}: session lifecycle is busy; nothing was restarted");
                } else if let Some(cause) = [
                    ManagedResumeCause::PreviousProbeFailed,
                    ManagedResumeCause::PreviousProbeFailedInSandboxTranscript,
                    ManagedResumeCause::AutomaticResumeDisabled,
                ]
                .into_iter()
                .find(|cause| cause.as_str() == code)
                {
                    println!("✗ {title}:");
                    for line in cause.message().lines() {
                        println!("  {line}");
                    }
                } else {
                    println!(
                        "✗ {title}: restart failed ({}); check the Daemon logs",
                        super::terminal_text(&code)
                    );
                }
            }
            NotAttempted => {
                failures += 1;
                println!("✗ {title}: restart not attempted; Daemon shutting down");
            }
            Unconfirmed => {
                failures += 1;
                println!("✗ {title}: restart outcome unconfirmed. {INSPECT}");
            }
        }
    }
    anyhow::ensure!(
        failures == 0,
        "{failures} session restart(s) failed or unconfirmed"
    );
    Ok(())
}

async fn restart_current_session(profile: &str, identifier: &str) -> Result<()> {
    use crate::acp::client::HttpClient;
    use crate::cli::daemon_start::require_config_daemon;

    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let client = HttpClient::new(require_config_daemon().await?)?;
    let (daemon, info, row) = row_from_snapshot(
        client.daemon_client().await?,
        Some(profile),
        pick_by_identifier(identifier),
    )
    .await
    .map_err(sanitize_start_error)?;
    let size = crate::terminal::get_size().and_then(|(cols, rows)| {
        Some(crate::daemon::TerminalSize {
            cols: std::num::NonZeroU16::new(cols)?,
            rows: std::num::NonZeroU16::new(rows)?,
        })
    });
    let terminal = row.view == crate::daemon::View::Terminal;
    daemon
        .restart_session(
            &row.id,
            &RestartSessionBody {
                size,
                expected_terminal_profile: terminal.then_some(row.profile),
                ..Default::default()
            },
            &info.epoch,
        )
        .await
        .map_err(|error| {
            if terminal {
                restart_terminal_refusal(error, &row.id)
            } else {
                refusal(error, &row.id)
            }
        })?;
    let title = super::terminal_text(&row.title);
    println!("✓ Restarted session: {title}");
    Ok(())
}

fn restart_terminal_refusal(error: DaemonClientError, id: &str) -> anyhow::Error {
    use reqwest::StatusCode;
    match error {
        DaemonClientError::Status { status: StatusCode::UNPROCESSABLE_ENTITY, .. } => {
            anyhow::anyhow!("Daemon does not support guarded Terminal restart; upgrade it and restart it on the Daemon host")
        }
        DaemonClientError::Status { code: Some(ApiErrorCode::StaleTarget), .. } => {
            anyhow::anyhow!("The selected Terminal session changed; nothing was restarted")
        }
        DaemonClientError::Status {
            code: Some(ApiErrorCode::StartFailed | ApiErrorCode::BeforeStartHookFailed),
            ..
        } => refusal(error, id),
        DaemonClientError::Committed { code, .. }
            if code != ApiErrorCode::LaunchIndeterminate =>
        {
            refusal(error, id)
        }
        DaemonClientError::Status { status, code, .. }
            if code != Some(ApiErrorCode::LaunchIndeterminate)
                && code != Some(ApiErrorCode::OutcomeUnconfirmed)
                && !status.is_server_error()
                && !status.is_redirection()
                && status != StatusCode::REQUEST_TIMEOUT
                && !(status == StatusCode::CONFLICT && code.is_none()) =>
        {
            refusal(error, id)
        }
        error => refusal(error, id).context(format!(
            "Restart outcome unconfirmed for session '{}'; inspect it with `aoe session show` against the same Daemon and profile before retrying",
            super::terminal_text(id),
        )),
    }
}

async fn attach_session(profile: &str, args: SessionIdArgs) -> Result<()> {
    if let Some(url) = std::env::var_os("AOE_DAEMON_URL") {
        anyhow::ensure!(
            url.to_str().is_some_and(|url| url.trim().is_empty()),
            "Terminal attach requires the local Daemon. Unset AOE_DAEMON_URL and try again."
        );
    }
    let endpoint = super::daemon_start::require_local_read_daemon().await?;
    anyhow::ensure!(
        endpoint.unix_path().is_some(),
        "Terminal attach requires the local Unix socket."
    );
    let daemon = crate::acp::client::HttpClient::new(endpoint)?
        .daemon_client()
        .await?;
    let info = daemon
        .runtime_info()
        .await
        .map_err(|error| refusal(error, &args.identifier))?;
    anyhow::ensure!(
        info.protocol_version == RUNTIME_PROTOCOL_VERSION && info.cli_terminal_attach,
        "The running Daemon does not support Terminal attach. Run `aoe serve --restart`, \
         or restart its foreground process or service, then try again."
    );
    let query = crate::daemon::TerminalAttachQuery {
        identifier: args.identifier,
        profile: profile.to_owned(),
    };
    let target = admit_terminal_attach(&daemon, &query, &info.epoch)
        .await
        .map_err(|error| attach_refusal(error, &query.identifier))?;
    anyhow::ensure!(
        info.tmux_socket.as_deref() == Some(target.pane.server.socket.as_str()),
        "The Daemon's tmux socket changed. Nothing was attached."
    );
    anyhow::ensure!(
        profile.is_empty() || profile == target.profile,
        "The selected session's profile changed. Nothing was attached."
    );
    verify_terminal_socket(info.tmux_socket.as_deref(), "attached")?;
    crate::tmux::Session::attach_to_observed(&target).map_err(|error| {
        if error.is::<crate::tmux::InputTargetChanged>() {
            anyhow::anyhow!("The selected pane changed. Nothing was attached.")
        } else {
            error
        }
    })
}

async fn admit_terminal_attach(
    daemon: &crate::daemon::DaemonClient,
    query: &crate::daemon::TerminalAttachQuery,
    epoch: &str,
) -> Result<crate::daemon::TerminalAttachTarget, DaemonClientError> {
    use tokio::time::{sleep, Duration, Instant};

    // Limits only new tries: once a Session is selected, the Daemon may take its own second.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match daemon.terminal_attach_target(query, epoch).await {
            Err(error) if attach_selection_busy(&error) && Instant::now() < deadline => {
                sleep(Duration::from_millis(100)).await;
            }
            response => return response,
        }
    }
}

fn attach_selection_busy(error: &DaemonClientError) -> bool {
    matches!(
        error,
        DaemonClientError::Status {
            code: Some(ApiErrorCode::AttachSelectionBusy),
            ..
        }
    )
}

fn attach_refusal(error: DaemonClientError, identifier: &str) -> anyhow::Error {
    use reqwest::StatusCode;

    let DaemonClientError::Status {
        status,
        code,
        body,
        truncated,
    } = error
    else {
        return refusal(error, identifier);
    };
    let message = match (code, status) {
        (Some(ApiErrorCode::SessionNotFound) | None, StatusCode::NOT_FOUND) => {
            return anyhow::anyhow!(
                "Session not found: {}. Run `aoe list` to see your sessions.",
                super::terminal_text(identifier)
            );
        }
        (Some(ApiErrorCode::ProfileNotFound), _) =>
            "That profile does not exist. Run `aoe profile list` to see your profiles.",
        (Some(ApiErrorCode::RuntimeEpochMismatch), _) =>
            "The Daemon changed before attach. Nothing was attached. Try again.",
        (Some(ApiErrorCode::CityhallMode), _) =>
            "This Daemon runs in CityHall mode. Nothing was attached.",
        (Some(ApiErrorCode::ReadOnly), _) =>
            "This Daemon is read-only. Nothing was attached.",
        (Some(ApiErrorCode::AccessPolicyDenied), _) =>
            "Terminal attach requires the local Daemon.",
        (Some(ApiErrorCode::AttachSelectionBusy | ApiErrorCode::LifecycleLocked), _) =>
            "The session is busy. Nothing was attached. Try again when the other operation finishes.",
        (Some(ApiErrorCode::AmbiguousSession), _) =>
            "More than one session matches. Specify its full ID.",
        (Some(ApiErrorCode::StaleTarget), _) =>
            "The selected session or pane changed. Nothing was attached. Try again.",
        (Some(ApiErrorCode::SessionTrashed), _) =>
            return anyhow::anyhow!(crate::session::StartBlocked::Trashed),
        (Some(ApiErrorCode::SessionNotRunning | ApiErrorCode::SurfaceUnavailable | ApiErrorCode::LaunchIndeterminate), _) if !truncated => {
            #[derive(serde::Deserialize)]
            struct AttachRefusal {
                message: String,
            }
            if let Ok(refusal) = serde_json::from_str::<AttachRefusal>(&body) {
                return anyhow::anyhow!("{}", super::terminal_text(&refusal.message));
            }
            "The Daemon refused Terminal attach. Run `aoe list` to check the session."
        }
        _ =>
            "The Daemon could not verify the session's pane. Nothing was attached. Check the Daemon logs before trying again.",
    };
    anyhow::anyhow!(message)
}

const WAIT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const WAIT_TIMEOUT_EXIT_CODE: i32 = 124;

#[derive(Debug, PartialEq, Eq)]
enum WaitDecision {
    Matched,
    Terminated,
    TimedOut,
    Continue,
}

/// Termination wins over a match, so a vanished session never satisfies `--until error` or
/// `--until idle`. Otherwise a match wins, so an already-satisfied wait returns on its first poll.
fn wait_decision(
    current: Status,
    targets: &[Status],
    terminated: bool,
    elapsed: std::time::Duration,
    timeout: std::time::Duration,
) -> WaitDecision {
    if terminated {
        WaitDecision::Terminated
    } else if targets.contains(&current) {
        WaitDecision::Matched
    } else if elapsed >= timeout {
        WaitDecision::TimedOut
    } else {
        WaitDecision::Continue
    }
}

fn confirmed_terminated(inst: &Instance) -> bool {
    let existence = inst
        .tmux_session()
        .map_or(crate::tmux::SessionExistence::Unknown, |s| s.existence());
    is_terminated(
        inst.status,
        &inst.last_error,
        inst.has_fresh_launch_reservation(crate::time::Timestamp::now()),
        existence,
    )
}

/// Take durable lifecycle fields from the stored row, keeping `live`'s detection state.
fn adopt_stored(live: &Instance, mut stored: Instance) -> Result<Instance> {
    bail_if_acp(&stored, "wait")?;
    stored.merge_runtime_from_reload(live);
    Ok(stored)
}

async fn wait_session(profile: &str, args: WaitArgs) -> Result<()> {
    let storage = Storage::open_unwatched(profile)?;
    let profile = storage.profile();
    let (instances, _) = storage.load_with_groups()?;
    let inst = super::resolve_session(&args.identifier, &instances)?;
    bail_if_acp(inst, "wait")?;
    let mut live = inst.clone();
    crate::session::config::profile_config::resolve_config_or_warn(profile);

    let targets: Vec<Status> = args.until.iter().map(|s| (*s).into()).collect();
    let timeout = std::time::Duration::from_millis(args.timeout);
    let start = std::time::Instant::now();
    let mut first = true;
    loop {
        crate::tmux::refresh_session_cache();
        // The first poll must decide on its own; later polls share one detection state so a
        // Running to Idle transition can be confirmed by a second observation.
        if first {
            live.update_status_once(None, None);
            first = false;
        } else {
            let stored = storage
                .load()?
                .into_iter()
                .find(|i| i.id == live.id)
                .with_context(|| format!("session '{}' was removed", live.title))?;
            live = adopt_stored(&live, stored)?;
            live.update_status_with_metadata(None, None);
        }
        tracing::debug!(target: "cli.session", "wait poll status={}", live.status.as_str());
        let elapsed = start.elapsed();
        // The poll may have lost a vanishing pane; reread liveness before deciding.
        crate::tmux::refresh_session_cache();
        match wait_decision(
            live.status,
            &targets,
            confirmed_terminated(&live),
            elapsed,
            timeout,
        ) {
            WaitDecision::Matched => {
                println!("{}", live.status.as_str());
                return Ok(());
            }
            WaitDecision::Terminated => bail!("session '{}' is not running", live.title),
            WaitDecision::TimedOut => {
                eprintln!(
                    "Error: timed out after {}ms waiting for '{}' (last status: {})",
                    args.timeout,
                    live.title,
                    live.status.as_str()
                );
                std::process::exit(WAIT_TIMEOUT_EXIT_CODE);
            }
            WaitDecision::Continue => {
                tokio::time::sleep(WAIT_POLL_INTERVAL.min(timeout - elapsed)).await;
            }
        }
    }
}

async fn capture_session(profile: &str, args: CaptureArgs) -> Result<()> {
    let storage = Storage::open_unwatched(profile)?;
    let (instances, _) = storage.load_with_groups()?;

    let inst = if let Some(id) = &args.identifier {
        super::resolve_session(id, &instances)?
    } else {
        let current_session = std::env::var("TMUX_PANE")
            .ok()
            .and_then(|_| crate::tmux::get_current_session_name());

        if let Some(session_name) = current_session {
            instances
                .iter()
                .find(|i| crate::tmux::agent_session_belongs_to(&session_name, &i.id))
                .ok_or_else(|| {
                    anyhow::anyhow!("Current tmux session is not an Agent of Empires session")
                })?
        } else {
            bail!("Not in a tmux session. Specify a session ID or run inside tmux.");
        }
    };

    crate::session::config::profile_config::resolve_config_or_warn(profile);

    if inst.is_structured() {
        eprintln!(
            "Structured session: there is no terminal pane to capture. Read the transcript with `aoe acp history {}`.",
            inst.id
        );
    }

    let tmux_session = crate::tmux::Session::new(&inst.id, &inst.title)?;

    let (content, status) = if !tmux_session.exists() {
        (String::new(), "stopped".to_string())
    } else {
        let captured = tmux_session.capture_pane_with_id(args.lines)?;
        let raw = captured.as_ref().map(|(_, raw)| raw.as_str());
        let pane = captured.as_ref().map_or("", |(pane, _)| pane);
        let status = captured_status(profile, inst, &tmux_session, raw, args.lines, pane);
        let raw = captured.map(|(_, raw)| raw).unwrap_or_default();
        let content = if args.strip_ansi {
            crate::tmux::utils::strip_ansi(&raw)
        } else {
            raw
        };
        (content, format!("{:?}", status).to_lowercase())
    };

    if args.json {
        let output = CaptureOutput {
            id: inst.id.clone(),
            title: inst.title.clone(),
            status,
            tool: inst.tool.clone(),
            content,
            lines: args.lines,
        };
        super::output::print_json(&output)?;
    } else {
        print!("{}", content);
    }

    Ok(())
}

/// The status shown beside a capture, the stored one when nothing decides. A dead pane is an
/// error whatever its last frame reads as, as in the status poll.
fn captured_status(
    profile: &str,
    inst: &Instance,
    session: &crate::tmux::Session,
    raw: Option<&str>,
    lines: usize,
    pane: &str,
) -> Status {
    let status = if let Some((status, _)) = inst.detect_pane_now(
        profile,
        session,
        raw.map(|raw| (raw, lines)),
        (!pane.is_empty()).then_some(pane),
    ) {
        status.unwrap_or(inst.status)
    } else {
        let rules_tool =
            crate::tmux::status_rules::detection_tool(profile, &inst.tool, &inst.detect_as);
        let hook = crate::hooks::read_hook_status(&inst.id)
            .filter(|_| !crate::tmux::status_rules::has_rules(profile, &rules_tool));
        match hook {
            Some(status) => status,
            None => session
                .detect_status(profile, &rules_tool)
                .unwrap_or(inst.status),
        }
    };
    match status {
        Status::Idle | Status::Running | Status::Waiting if session.is_pane_dead() => Status::Error,
        other => other,
    }
}

async fn rename_session(profile: &str, args: RenameArgs) -> Result<()> {
    use crate::acp::client::{discovery::discover_env, HttpClient};
    use crate::cli::daemon_start::require_local_read_daemon;
    use crate::daemon::{CliRenameOptions, RenameSessionBody};

    anyhow::ensure!(
        args.title.is_some() || args.group.is_some() || args.branch.is_some(),
        "At least one of --title, --group or --branch must be specified"
    );
    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = match discover_env() {
        Some(endpoint) => {
            anyhow::ensure!(
                args.identifier.is_some(),
                "Specify a session ID or title when using a remote Daemon."
            );
            endpoint
        }
        None => require_local_read_daemon().await?,
    };
    let local = endpoint.unix_path().is_some();
    let (client, info, _) = HttpClient::new(endpoint)?.runtime_mutation_client().await?;
    anyhow::ensure!(
        info.protocol_version == RUNTIME_PROTOCOL_VERSION && info.health == RuntimeHealth::Healthy,
        "Daemon runtime is not ready"
    );
    anyhow::ensure!(
        info.cli_rename,
        "Daemon does not support profile-fenced session rename; upgrade the Daemon"
    );
    anyhow::ensure!(!info.read_only, "Daemon is read-only; request refused");
    anyhow::ensure!(
        info.interaction_capabilities.mutations,
        "Daemon does not allow mutations"
    );

    let contents = client.runtime_snapshot(&info.epoch).await?.contents;
    let row = select_name_edit_target(profile, args.identifier.as_deref(), local, &info, contents)
        .await?;
    let explicit_branch = args.branch.is_some();
    let outcome = client
        .rename_session(
            &row.id,
            &RenameSessionBody {
                title: args.title,
                group: args.group.map(|group| group.trim().to_owned()),
                profile: None,
                rename_branch: args.rename_branch,
                cli: Some(CliRenameOptions {
                    expected_profile: row.profile,
                    branch: args.branch,
                }),
            },
            &info.epoch,
        )
        .await
        .map_err(rename_mutation_error)?
        .outcome;
    let receipt = outcome.cli.context(RENAME_UNCONFIRMED)?;
    use super::terminal_text;
    for warning in outcome.warnings {
        eprintln!("Warning: {}", terminal_text(&warning));
    }
    if let Some(path) = receipt.new_path {
        println!("✓ Worktree moved to: {}", terminal_text(&path));
    }
    if let Some(branch) = receipt.new_branch {
        let branch = terminal_text(&branch);
        if explicit_branch {
            println!("✓ Branch renamed to: {branch} (worktree directory unchanged)");
        } else {
            println!("  Branch renamed to: {branch}");
        }
    }
    let title = terminal_text(&receipt.title);
    if receipt.old_title != receipt.title {
        println!(
            "✓ Renamed session: {} → {title}",
            terminal_text(&receipt.old_title)
        );
    } else {
        println!("✓ Updated session: {title}");
    }
    Ok(())
}

const RENAME_UNCONFIRMED: &str =
    "Rename outcome unconfirmed; check the session and worktree before retrying";

fn rename_mutation_error(error: DaemonClientError) -> anyhow::Error {
    use reqwest::StatusCode;

    match &error {
        DaemonClientError::Status {
            code: Some(ApiErrorCode::ProfileMismatch),
            ..
        } => anyhow::anyhow!(
            "Session no longer belongs to the selected profile; nothing was renamed"
        ),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::RuntimeEpochMismatch),
            ..
        } => anyhow::anyhow!("Daemon changed before the rename. Reconnect before sending changes."),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::OutcomeUnconfirmed),
            ..
        } => anyhow::anyhow!(RENAME_UNCONFIRMED),
        DaemonClientError::Status { status, code, .. }
            if *code == Some(ApiErrorCode::RenameNotApplied)
                || (status.is_client_error() && *status != StatusCode::REQUEST_TIMEOUT) =>
        {
            anyhow::anyhow!("{}", super::terminal_text(&error.to_string()))
        }
        _ => anyhow::anyhow!("{}", super::terminal_text(&error.to_string()))
            .context(RENAME_UNCONFIRMED),
    }
}

async fn select_name_edit_target(
    profile: &str,
    identifier: Option<&str>,
    local: bool,
    info: &RuntimeInfo,
    mut contents: RuntimeContents,
) -> Result<SessionResponse> {
    let profile = runtime_profile(profile, &contents.default_profile, &contents.profiles)?;
    if let Some(identifier) = identifier {
        contents.sessions.retain(|row| row.profile == profile);
        return super::resolve_session(identifier, &contents.sessions).cloned();
    }
    anyhow::ensure!(
        local && info.local_owner,
        "Specify a session ID or title when using a remote Daemon."
    );
    let socket = info
        .tmux_socket
        .clone()
        .context("Daemon has no local tmux socket. Specify a session ID or title.")?;
    let caller = tokio::task::spawn_blocking(move || {
        crate::tmux::current_session_for_current_pane_on(Some(&socket))
    })
    .await??
    .context("Not in a managed tmux session. Specify a session ID or run inside tmux.")?;
    let mut matches = contents.sessions.into_iter().filter(|row| {
        crate::tmux::agent_session_belongs_to_marked(&caller.name, caller.kind, &row.id)
    });
    let row = matches
        .next()
        .context("Current tmux session is not an Agent of Empires session")?;
    anyhow::ensure!(
        matches.next().is_none(),
        "Current tmux session matches multiple sessions. Specify a full session ID."
    );
    anyhow::ensure!(
        row.profile == profile,
        "Current tmux session is not in the selected profile"
    );
    Ok(row)
}

async fn set_worktree_name(profile: &str, args: SetWorktreeNameArgs) -> Result<()> {
    use crate::acp::client::{discovery::discover_env, HttpClient};
    use crate::cli::daemon_start::require_local_read_daemon;

    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = match discover_env() {
        Some(endpoint) => {
            anyhow::ensure!(
                args.identifier.is_some(),
                "Specify a session ID or title when using a remote Daemon."
            );
            endpoint
        }
        None => require_local_read_daemon().await?,
    };
    let local = endpoint.unix_path().is_some();
    let (client, info, _) = HttpClient::new(endpoint)
        .map_err(worktree_name_terminal_error)?
        .runtime_mutation_client()
        .await
        .map_err(worktree_name_terminal_error)?;
    anyhow::ensure!(
        info.protocol_version == RUNTIME_PROTOCOL_VERSION && info.health == RuntimeHealth::Healthy,
        "Daemon runtime is not ready"
    );
    anyhow::ensure!(
        info.cli_set_worktree_name,
        "Daemon does not support CLI worktree name edits; upgrade the Daemon"
    );

    let contents = client
        .runtime_snapshot(&info.epoch)
        .await
        .map_err(worktree_name_terminal_error)?
        .contents;
    let row = select_name_edit_target(profile, args.identifier.as_deref(), local, &info, contents)
        .await?;
    let outcome = client
        .set_worktree_name(
            &row.id,
            &crate::daemon::SetWorktreeNameBody {
                name: args.name,
                rename_branch: args.rename_branch,
                expected_profile: Some(row.profile),
            },
            &info.epoch,
        )
        .await
        .map_err(worktree_name_mutation_error)?
        .outcome;
    let path = outcome.new_path.context(
        "Worktree edit outcome is unconfirmed; check the session and worktree before retrying",
    )?;
    for warning in outcome.warnings {
        eprintln!("Warning: {}", super::terminal_text(&warning));
    }
    println!("✓ Worktree moved to: {}", super::terminal_text(&path));
    if let Some(branch) = outcome.new_branch {
        println!("  Branch renamed to: {}", super::terminal_text(&branch));
    }
    Ok(())
}

fn worktree_name_terminal_error(error: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("{}", super::terminal_text(&error.to_string()))
}

fn worktree_name_mutation_error(error: DaemonClientError) -> anyhow::Error {
    let message = || worktree_name_terminal_error(&error);
    use reqwest::StatusCode;

    match &error {
        DaemonClientError::Status {
            code: Some(ApiErrorCode::ProfileMismatch),
            ..
        } => anyhow::anyhow!("Session no longer belongs to the selected profile"),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::RuntimeEpochMismatch),
            ..
        } => anyhow::anyhow!(
            "Daemon changed before the worktree edit. Reconnect before sending changes."
        ),
        DaemonClientError::Status { status, .. }
            if status.is_client_error() && *status != StatusCode::REQUEST_TIMEOUT =>
        {
            message()
        }
        _ => message().context(
            "Worktree edit outcome may be unknown; check the session and worktree before retrying",
        ),
    }
}

async fn current_session(args: CurrentArgs) -> Result<()> {
    let current_session = std::env::var("TMUX_PANE")
        .ok()
        .and_then(|_| crate::tmux::get_current_session_name());

    let session_name = current_session.ok_or_else(|| anyhow::anyhow!("Not in a tmux session"))?;

    let profiles = crate::session::list_profiles()?;

    for profile_name in &profiles {
        if let Ok(storage) = Storage::open_unwatched(profile_name) {
            if let Ok((instances, _)) = storage.load_with_groups() {
                if let Some(inst) = instances
                    .iter()
                    .find(|i| crate::tmux::agent_session_belongs_to(&session_name, &i.id))
                {
                    if args.json {
                        #[derive(Serialize)]
                        struct CurrentInfo {
                            session: String,
                            profile: String,
                            id: String,
                        }
                        let info = CurrentInfo {
                            session: inst.title.clone(),
                            profile: profile_name.clone(),
                            id: inst.id.clone(),
                        };
                        super::output::print_json(&info)?;
                    } else if args.quiet {
                        println!("{}", inst.title);
                    } else {
                        println!("Session: {}", inst.title);
                        println!("Profile: {}", profile_name);
                        println!("ID:      {}", inst.id);
                    }
                    return Ok(());
                }
            }
        }
    }

    bail!("Current tmux session is not an Agent of Empires session")
}

async fn set_session_id(profile: &str, args: SetSessionIdArgs) -> Result<()> {
    let (daemon, info) =
        super::maintenance_client("CLI set-session-id", |info| info.cli_set_session_id).await?;
    let snapshot = daemon.runtime_snapshot(&info.epoch).await?;
    let contents = &snapshot.contents;
    if contents.health != RuntimeHealth::Healthy {
        use crate::daemon::ReloadFailureCode;
        if info.local_owner && profile.is_empty() {
            bail!("No resume target was written. Specify --profile to repair a known profile while the Daemon is degraded.");
        }
        anyhow::ensure!(
            info.local_owner
                && contents.profiles.iter().any(|entry| entry.name == profile)
                && matches!(&contents.health, RuntimeHealth::Degraded {
                    code: ReloadFailureCode::ProfileData,
                    profiles,
                } if !profiles.is_empty() && !profiles.iter().any(|name| name == profile)),
            "No resume target was written. Restore the Daemon's profile data and retry."
        );
    }
    let (_, row) = select_snapshot_row(
        snapshot,
        Some(profile),
        pick_by_identifier(&args.identifier),
    )?;
    let body = crate::daemon::SetSessionIdBody {
        expected_profile: row.profile,
        expected_title: row.title,
        expected_created_at: row.created_at,
        expected_generation: row.lifecycle_generation,
        expected_view: row.view,
        session_id: args.session_id.trim().into(),
        store: args.store,
    };
    daemon
        .set_session_id(&row.id, &body, &info.epoch)
        .await
        .map_err(super::maintenance_apply_error)?;
    let title = super::terminal_text(&body.expected_title);
    if body.session_id.is_empty() {
        println!("✓ Cleared resume intent for '{title}' (next launches will be fresh)");
    } else {
        println!(
            "✓ Set resume target for '{}': {}",
            title,
            super::terminal_text(&body.session_id)
        );
    }
    Ok(())
}

async fn add_project(profile: &str, args: AddProjectArgs) -> Result<()> {
    use super::terminal_text;
    use crate::acp::client::HttpClient;
    use crate::cli::daemon_start::require_config_daemon;
    use crate::daemon::{AttachProjectBody, AttachedWorkerOutcome};

    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = require_config_daemon().await?;
    let local = endpoint.unix_path().is_some();
    let (daemon, info, _) = HttpClient::new(endpoint)?.runtime_mutation_client().await?;
    anyhow::ensure!(
        info.cli_attach_project,
        "Daemon does not support profile-fenced project attachment; upgrade the Daemon"
    );
    anyhow::ensure!(
        info.interaction_capabilities.mutations,
        "Daemon does not allow mutations"
    );
    let (_, row) = snapshot_row(
        &daemon,
        &info,
        Some(profile),
        pick_by_identifier(&args.identifier),
    )
    .await?;

    let mut project = args.project;
    if local {
        let path = std::path::Path::new(&project);
        if path.is_relative() && path.exists() {
            project = std::env::current_dir()?
                .join(path)
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("The project path is not valid UTF-8"))?;
        }
    }
    eprintln!(
        "Attaching '{}' to '{}'; this can take several minutes.",
        terminal_text(&project),
        terminal_text(&row.title)
    );
    let body = AttachProjectBody {
        project,
        attach_existing_branch: args.attach_existing_branch,
        expected_profile: Some(row.profile),
    };
    let outcome = daemon
        .attach_session_project(&row.id, &body, &info.epoch)
        .await
        .map_err(|error| add_project_error(error, &row.id))?
        .outcome;
    let attached = outcome.attached;
    println!(
        "Attached '{}' to session '{}'",
        terminal_text(&attached.name),
        terminal_text(&row.title)
    );
    println!("  Worktree: {}", terminal_text(&attached.worktree_path));
    println!(
        "  Branch:   {} ({})",
        terminal_text(&attached.branch),
        if attached.branch_created {
            "created"
        } else {
            "existing, aoe will not delete it"
        }
    );
    if let Some(moved_to) = attached.moved_to {
        println!("  Workspace: {}", terminal_text(&moved_to));
        println!("  This session is now a multi-repo workspace; its working directory moved to the path above.");
    }
    for warning in outcome.warnings {
        println!("  Warning:  {}", terminal_text(&warning));
    }
    match outcome.worker {
        AttachedWorkerOutcome::Restarted => {
            println!("The agent restarted with the attached project.")
        }
        AttachedWorkerOutcome::NotRunning => println!("No agent restart was needed."),
        AttachedWorkerOutcome::RestartFailed { message } => {
            println!(
                "Project attachment committed, but the agent restart was not confirmed: {}",
                terminal_text(&message)
            );
        }
    }
    Ok(())
}

fn add_project_error(error: DaemonClientError, id: &str) -> anyhow::Error {
    let message = match error {
        DaemonClientError::Status { code: Some(code), .. } => match code {
            ApiErrorCode::ProfileMismatch => "Session changed profiles; no project was attached",
            ApiErrorCode::SessionRunning => "The session is active; wait for its turn to finish or stop the session first",
            ApiErrorCode::SessionArchived => "Unarchive the session before attaching a project",
            ApiErrorCode::SessionTrashed => "Restore the session before attaching a project",
            ApiErrorCode::AttachBranchExists | ApiErrorCode::AttachProjectRefused => {
                let mut message = error.to_string();
                message.retain(|ch| ch == '\n' || !ch.is_control());
                return anyhow::anyhow!(message);
            }
            ApiErrorCode::AttachResumeBound => "The conversation is bound to the current working directory. Clear the resume target before attaching to start a new conversation",
            ApiErrorCode::RuntimeEpochMismatch => "The Daemon changed before the request; no project was attached",
            ApiErrorCode::SessionNotFound => "The selected session no longer exists",
            ApiErrorCode::ReadOnly => "The Daemon is read-only; no project was attached",
            ApiErrorCode::CityhallMode | ApiErrorCode::AccessPolicyDenied => "Daemon policy refused project attachment",
            _ => return unknown_add_project_outcome(id),
        },
        DaemonClientError::Status { status, .. }
            if matches!(status, reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN) =>
        {
            return anyhow::anyhow!("Project attachment refused (HTTP {status})");
        }
        _ => return unknown_add_project_outcome(id),
    };
    anyhow::anyhow!("{message}")
}

fn unknown_add_project_outcome(id: &str) -> anyhow::Error {
    let id = super::terminal_text(id);
    anyhow::anyhow!(
        "Project attachment outcome unconfirmed for session '{id}'; inspect it with `aoe session show --json {}` on the same Daemon and profile before retrying. Check the Daemon log for any retained checkout path",
        shell_words::quote(&id),
    )
}

async fn set_base(profile: &str, args: SetBaseArgs) -> Result<()> {
    if !args.clear && args.branch.is_none() {
        bail!("Provide a branch ref or pass --clear to remove the override.");
    }
    let new_value = if args.clear {
        None
    } else {
        let trimmed = args.branch.as_deref().unwrap_or("").trim().to_string();
        if trimmed.is_empty() {
            bail!("Branch name is empty. Pass --clear to remove the override.");
        }
        Some(trimmed)
    };

    use crate::acp::client::{discovery::discover_env, HttpClient};
    use crate::cli::daemon_start::require_daemon;

    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = match discover_env() {
        Some(endpoint) => endpoint,
        None => require_daemon().await?,
    };
    let (daemon, info, baseline) = HttpClient::new(endpoint)?
        .runtime_mutation_client()
        .await
        .map_err(|error| anyhow::anyhow!("{}", super::terminal_text(&error.to_string())))?;
    anyhow::ensure!(
        info.cli_set_base_selection,
        "Daemon does not support strict set-base; upgrade the Daemon"
    );
    anyhow::ensure!(
        info.protocol_version == RUNTIME_PROTOCOL_VERSION && info.health == RuntimeHealth::Healthy,
        "Daemon runtime is not ready"
    );
    anyhow::ensure!(
        info.interaction_capabilities.mutations,
        "Daemon does not allow mutations"
    );
    let (cursor, selection) = daemon
        .select_set_base(profile, &args.identifier, args.repo.as_deref(), &baseline)
        .await
        .map_err(|error| match error {
            DaemonClientError::SetBaseSelectionRefused(refusal) => {
                anyhow::anyhow!("{}", refusal.display_for(&args.identifier))
            }
            DaemonClientError::SetBaseRefused(refusal) => {
                set_base_refusal_error(refusal, args.repo.as_deref())
            }
            error => anyhow::anyhow!("{}", super::terminal_text(&error.to_string())),
        })?;
    let body = crate::daemon::SetBaseBody {
        profile: selection.profile,
        identifier: args.identifier,
        selected_repo: selection.repo,
        base_branch: new_value,
        repo: args.repo,
        expected_generation: args.expected_generation,
    };
    let outcome = daemon
        .set_base(&selection.session_id, &body, &cursor, selection.generation)
        .await
        .map_err(|error| set_base_error(error, &body))?;
    let title = super::terminal_text(&outcome.title);
    let label = match &outcome.repo {
        Some(name) => format!("'{title}' / '{}'", super::terminal_text(name)),
        None => format!("'{title}'"),
    };
    match &outcome.base_branch {
        Some(v) => println!("✓ Set diff base for {}: {}", label, super::terminal_text(v)),
        None => println!("✓ Cleared diff base override for {}", label),
    }
    Ok(())
}

fn set_base_refusal_error(
    refusal: crate::daemon::SetBaseRefusal,
    repo: Option<&str>,
) -> anyhow::Error {
    use crate::daemon::SetBaseRefusal;
    let choices = |available: &[String]| {
        available
            .iter()
            .map(|name| super::terminal_text(name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match refusal {
        SetBaseRefusal::RepoNotApplicable => anyhow::anyhow!(
            "This session has no workspace repos. Drop --repo to set its own diff base."
        ),
        SetBaseRefusal::UnknownRepo { available } => anyhow::anyhow!(
            "Unknown repo '{}'. This session has: {}",
            super::terminal_text(repo.unwrap_or_default()),
            choices(&available),
        ),
        SetBaseRefusal::RepoRequired { available } => anyhow::anyhow!(
            "Pass --repo <name> to pick a workspace repo. Available: {}",
            choices(&available),
        ),
        SetBaseRefusal::TargetChanged => anyhow::anyhow!(
            "Diff base target changed; check the session before running the command again"
        ),
        SetBaseRefusal::GenerationMismatch { expected, actual } => {
            anyhow::anyhow!("Diff base changed since generation {expected}, current is {actual}")
        }
    }
}

fn set_base_error(error: DaemonClientError, body: &crate::daemon::SetBaseBody) -> anyhow::Error {
    match error {
        DaemonClientError::SetBaseRefused(refusal) => {
            set_base_refusal_error(refusal, body.repo.as_deref())
        }
        DaemonClientError::Status { status, code, .. }
            if (status.is_redirection()
                || status.is_server_error()
                || status == reqwest::StatusCode::REQUEST_TIMEOUT)
                && code != Some(ApiErrorCode::OutcomeUnconfirmed) =>
        {
            unknown_set_base_outcome(anyhow::anyhow!("Daemon returned HTTP {status}"))
        }
        DaemonClientError::Status {
            code: Some(ApiErrorCode::BranchNotFound),
            ..
        } => {
            anyhow::anyhow!(
                "Branch '{}' does not resolve in the selected checkout",
                super::terminal_text(body.base_branch.as_deref().unwrap_or_default())
            )
        }
        DaemonClientError::Status {
            code: Some(ApiErrorCode::SessionTrashed),
            ..
        } => {
            anyhow::anyhow!("A session in trash cannot change its diff base; restore it first")
        }
        DaemonClientError::Status { .. } => {
            anyhow::anyhow!("{}", super::terminal_text(&error.to_string()))
        }
        _ => unknown_set_base_outcome(error.into()),
    }
}

fn unknown_set_base_outcome(error: anyhow::Error) -> anyhow::Error {
    error.context(
        "Set-base outcome may be unknown; check the session before running the command again",
    )
}

#[cfg(test)]
mod recovery_restart_args_tests {
    use super::SessionCommands;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: SessionCommands,
    }

    #[test]
    fn restart_recovery_requires_an_explicit_action() {
        for (flag, expected) in [
            (None, (false, false)),
            (Some("--same"), (true, false)),
            (Some("--fresh"), (false, true)),
        ] {
            let args = ["aoe", "restart", "session"].into_iter().chain(flag);
            let SessionCommands::Restart(args) = Cli::try_parse_from(args).unwrap().command else {
                panic!("expected restart");
            };
            assert_eq!((args.same, args.fresh), expected);
        }
    }

    #[test]
    fn conflicting_restart_intents_are_rejected() {
        for argv in [
            &["aoe", "restart", "session", "--same", "--fresh"][..],
            &["aoe", "restart", "--all", "--same"][..],
            &["aoe", "restart", "--all", "--fresh"][..],
            &["aoe", "restart", "session", "--same", "--tool", "codex"][..],
            &[
                "aoe",
                "restart",
                "session",
                "--fresh",
                "--to-profile",
                "other",
            ][..],
            &["aoe", "restart", "session", "--all"][..],
        ] {
            assert!(Cli::try_parse_from(argv).is_err(), "{argv:?}");
        }
    }
}

#[cfg(test)]
mod dead_pane_tests {
    use super::captured_status;
    use crate::session::{Instance, Status};
    use crate::tmux::test_helpers::{
        only_pane_id, require_tmux, settle_server, wait_for_pane_dead, TmuxTestSession,
    };

    /// A failed capture still reads the hook, as the status poll does, and otherwise keeps the
    /// stored status.
    #[test]
    #[serial_test::serial]
    fn a_failed_capture_reads_the_hook_before_the_stored_status() {
        let _home = crate::session::test_support::isolate_app_dir();
        let cache = crate::tmux::SessionCacheGuard::capture();
        for (hook, want) in [(Some("idle"), Status::Idle), (None, Status::Waiting)] {
            let mut inst = Instance::new("failed capture", "/tmp/failed-capture");
            inst.tool = "claude".into();
            inst.source_profile = "default".into();
            inst.status = Status::Waiting;
            // No pane exists, so every capture fails.
            let session = inst.tmux_session().unwrap();
            cache.force_present(&[session.name()]);
            if let Some(hook) = hook {
                let dir = crate::hooks::ensure_instance_dir_path(&inst.id).unwrap();
                std::fs::write(dir.join("status"), hook).unwrap();
            }
            let captured = captured_status("default", &inst, &session, None, 50, "");
            inst.update_status_with_metadata(None, Some(session.name()));
            crate::hooks::cleanup_hook_status_dir(&inst.id);
            assert_eq!((inst.status, captured), (want, want), "{hook:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn configured_capture_and_poll_read_the_launch_owners_title_without_a_screen() {
        use crate::plugin::registry::{LoadedPlugin, ValidationState};
        use crate::session::{config::StatusRule, LaunchDeclaration, CAPTURE_FAILED_RULE};
        use crate::tmux::test_helpers::{
            pane_field, wait_for_pane_text, with_failed_pane_captures,
        };
        use crate::tmux::{self, InputLine, TmuxCommandDeadline};

        require_tmux!();
        const PROFILE: &str = "screenless-launch-title";
        const SCREEN: &str = "configured screen marker";
        const RUNNING_TITLE: &str = "Fixture plugin busy";
        let home = crate::session::test_support::isolate_app_dir();
        let _profile = tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
        let mut config = crate::session::Config::default();
        config
            .agents
            .entry("claude".into())
            .or_default()
            .status_rules = vec![StatusRule {
            status: crate::agents::HookStatus::Waiting,
            contains: Some(SCREEN.into()),
            regex: None,
        }];
        tmux::status_rules::install_from_config(PROFILE, &config);
        let _registry = crate::plugin::install_test_registry(vec![LoadedPlugin {
            manifest: toml::from_str(
                r#"
id = "aoe.screenless-capture"
name = "Screenless capture"
version = "1.0.0"
api_version = 76
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "claude"
command = "claude-next"
provider_versions = [">=1.0.0"]
[agent_integrations.launch]
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
id = "fixture_title_running"
status = "running"
region = "osc_title"
contains = "Fixture plugin busy"
[[agent_integrations.detection.pane]]
status = "waiting"
region = "osc_title"
contains = "Fixture plugin waiting"
"#,
            )
            .unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }]);
        let mut inst = Instance::new("screenless capture", home.path().to_str().unwrap());
        inst.tool = "claude".into();
        inst.source_profile = PROFILE.into();
        inst.status = Status::Idle;
        inst.launch_declaration = Some(LaunchDeclaration {
            plugin: "aoe.screenless-capture".into(),
            command: "claude-next".into(),
        });
        let session = inst.tmux_session().unwrap();
        settle_server();
        let _guard = TmuxTestSession::from_name(session.name());
        let launch = format!("printf '%s\\n' '{SCREEN}'; exec cat");
        let mut args = ["new-session", "-d", "-s", session.name(), &launch]
            .into_iter()
            .map(str::to_owned)
            .collect();
        tmux::utils::append_pane_base_index_args(&mut args, session.name());
        let tmux = |args: &[&str]| {
            let out = tmux::tmux_command().args(args).output().unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        tmux(&args.iter().map(String::as_str).collect::<Vec<_>>());
        let pane = only_pane_id(session.name());
        wait_for_pane_text(&pane, SCREEN);
        let set_title = |target: &str, title: &str| {
            tmux(&["select-pane", "-t", target, "-T", title]);
            assert_eq!(pane_field(target, "#{pane_title}"), title);
        };
        let cache = tmux::SessionCacheGuard::capture();
        cache.force_present(&[session.name()]);
        let mut metadata =
            tmux::agent_pane_metadata_by_name(session.name(), &TmuxCommandDeadline::new())
                .unwrap()
                .unwrap();
        assert_eq!(metadata.pane_id, pane);
        // Force polling to fetch the missing title from the real pane after the failed captures.
        metadata.pane_title = None;

        let check = |case, row: &Instance, want, readable| {
            let captured = session.capture_pane_with_id(50).unwrap();
            assert_eq!(captured.is_some(), readable, "{case}: initial CLI capture");
            let (target, raw) = captured
                .as_ref()
                .map_or(("", None), |(id, raw)| (id.as_str(), Some(raw.as_str())));
            assert_eq!(
                captured_status(PROFILE, row, &session, raw, 50, target),
                want,
                "{case}: CLI"
            );
            let mut polled = row.clone();
            polled.update_status_with_metadata(Some(&metadata), Some(session.name()));
            assert_eq!(polled.status, want, "{case}: poll");
        };
        set_title(&pane, RUNNING_TITLE);
        check("readable profile rule wins", &inst, Status::Waiting, true);
        with_failed_pane_captures(&pane, || {
            check(
                "only the launch owner's title matches",
                &inst,
                Status::Running,
                false,
            );
            assert_eq!(
                inst.detect_pane_and_input_line_now(PROFILE, &session, &pane),
                (
                    Some((None, CAPTURE_FAILED_RULE)),
                    InputLine::Unreadable,
                    None
                ),
                "a Running display read does not clear an unreadable input check"
            );
            let mut other = inst.clone();
            other.launch_declaration.as_mut().unwrap().command = "claude-previous".into();
            check(
                "launch declaration no longer matches",
                &other,
                Status::Idle,
                false,
            );
            set_title(&pane, "Fixture plugin waiting");
            check(
                "only Running is accepted without the screen",
                &inst,
                Status::Idle,
                false,
            );
        });

        let sibling = tmux::test_helpers::split_pane(session.name(), "exec cat");
        set_title(&sibling, RUNNING_TITLE);
        tmux(&["select-pane", "-t", &sibling]);
        set_title(&pane, "Fixture title without status");
        assert_eq!(pane_field(session.name(), "#{pane_id}"), sibling);
        assert_eq!(
            session
                .live_pane_target_with_deadline(&TmuxCommandDeadline::new())
                .unwrap(),
            pane
        );
        inst.status = Status::Waiting;
        with_failed_pane_captures(&pane, || {
            check(
                "a sibling's matching title is not evidence",
                &inst,
                Status::Waiting,
                false,
            );
        });

        let receiver_name = format!("{}-receiver", session.name());
        tmux(&["new-session", "-d", "-s", &receiver_name, "exec cat"]);
        let _receiver = TmuxTestSession::from_name(receiver_name.clone());
        tmux(&[
            "break-pane",
            "-d",
            "-s",
            &pane,
            "-t",
            &format!("={receiver_name}:"),
        ]);
        set_title(&pane, RUNNING_TITLE);
        set_title(&sibling, "Fixture title without status");
        with_failed_pane_captures(&sibling, || {
            check(
                "stale metadata names a moved pane",
                &inst,
                Status::Waiting,
                false,
            );
        });
    }

    /// A dead pane is an error to the status poll and to `session capture`, whatever its last
    /// frame shows; a live one keeps the status that frame gives it.
    #[test]
    #[serial_test::serial]
    fn a_dead_pane_is_an_error_to_the_poll_and_to_a_capture() {
        require_tmux!();
        const VIEWER: &str = "Showing detailed transcript \u{b7} ctrl+o to toggle";
        const DIALOG: &str =
            "Do you want to proceed?\n  \u{276f} 1. Yes\n    2. No\n\n  Esc to cancel";
        let home = crate::session::test_support::isolate_app_dir();
        let frame = home.path().join("frame.txt");
        let _registry = crate::plugin::install_test_registry(Vec::new());
        crate::tmux::detect::install_declared_pane_rules(vec![(
            "hookprobe".into(),
            "test.hookprobe".into(),
            toml::from_str(
                "mode = \"native_or_pane\"\n[[pane]]\nstatus = \"waiting\"\ncontains = \"proceed?\"",
            )
            .unwrap(),
        )]);
        // (agent, last frame, status before, dead, want); kiro has no manifest.
        for (tool, screen, before, dead, want) in [
            ("claude", VIEWER, Status::Running, true, Status::Error),
            ("claude", VIEWER, Status::Running, false, Status::Running),
            ("claude", DIALOG, Status::Idle, true, Status::Error),
            ("claude", DIALOG, Status::Idle, false, Status::Waiting),
            ("kiro", "Kiro", Status::Running, true, Status::Error),
            ("kiro", "Kiro", Status::Running, false, Status::Idle),
            (
                "hookprobe",
                "HOOK_READY",
                Status::Idle,
                false,
                Status::Running,
            ),
            ("hookprobe", "HOOK_READY", Status::Idle, true, Status::Error),
        ] {
            let case = format!("{tool} dead={dead} {screen:?}");
            // tmux scrolls the top line away when it reports the death.
            std::fs::write(&frame, format!("\n\n{screen}")).unwrap();
            let mut inst = Instance::new("dead pane", "/tmp/dead-pane");
            inst.tool = tool.into();
            inst.source_profile = "default".into();
            inst.status = before;
            let session = inst.tmux_session().unwrap();
            settle_server();
            let _guard = TmuxTestSession::from_name(session.name());
            let script = format!("cat '{}'; exec cat", frame.display());
            let mut args: Vec<String> = ["new-session", "-d", "-s", session.name()]
                .into_iter()
                .chain(["-x", "120", "-y", "40", &script])
                .map(str::to_owned)
                .collect();
            crate::tmux::utils::append_pane_base_index_args(&mut args, session.name());
            let tmux = |args: &[&str]| {
                let done = crate::tmux::tmux_command().args(args).status().unwrap();
                assert!(done.success(), "{case}: {args:?}");
            };
            tmux(&args.iter().map(String::as_str).collect::<Vec<_>>());
            let pane = only_pane_id(session.name());
            let painted = screen.lines().last().unwrap().trim();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !session.capture_pane(50).unwrap().contains(painted) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{case}: never painted"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if dead {
                tmux(&["set-option", "-p", "-t", &pane, "remain-on-exit", "on"]);
                tmux(&["send-keys", "-t", &pane, "C-d"]);
                wait_for_pane_dead(&pane);
            }
            crate::tmux::refresh_session_cache();

            if tool == "hookprobe" {
                let dir = crate::hooks::ensure_instance_dir_path(&inst.id).unwrap();
                std::fs::write(dir.join("status"), "running").unwrap();
            }
            let raw = session.capture_pane(50).unwrap();
            let captured = captured_status("default", &inst, &session, Some(&raw), 50, &pane);
            if tool == "hookprobe" && dead {
                let (direct, _) = inst
                    .detect_pane_now("default", &session, Some((&raw, 50)), Some(&pane))
                    .unwrap();
                assert_eq!(direct, Some(Status::Error));
            }
            inst.update_status_with_metadata(None, Some(session.name()));
            crate::hooks::cleanup_hook_status_dir(&inst.id);
            assert_eq!((inst.status, captured), (want, want), "{case}: {raw}");
        }
    }
}

#[cfg(test)]
mod wait_decision_tests {
    use super::is_terminated;
    use crate::session::{
        LastError, Status, TmuxAbsence, TMUX_SERVER_UNREACHABLE_ERROR, TMUX_SESSION_GONE_ERROR,
        TMUX_SESSION_GONE_LEAD,
    };

    #[test]
    fn only_confirmed_absence_is_termination() {
        use crate::tmux::SessionExistence::{Absent, Present, Unknown};
        let latched = |absence, message: &str| {
            let mut error = LastError::default();
            error.latch_tmux(absence, message);
            error
        };
        let gone = latched(TmuxAbsence::Gone, TMUX_SESSION_GONE_ERROR);
        // What a live pane printed, however it begins, is no latch.
        let printed = {
            let mut error = LastError::default();
            error.set(format!("{TMUX_SESSION_GONE_LEAD} Exiting."));
            error
        };
        let none = LastError::default();
        let cases = [
            (Status::Stopped, &none, false, Present, true),
            // tmux reports the session again, so its pane is no longer gone
            (Status::Error, &gone, false, Present, false),
            // the tmux server exits with its last session, so a later poll can't reach it
            (Status::Error, &gone, false, Unknown, true),
            (
                Status::Error,
                &latched(TmuxAbsence::Unreachable, TMUX_SERVER_UNREACHABLE_ERROR),
                false,
                Unknown,
                false,
            ),
            (Status::Error, &printed, false, Present, false),
            (Status::Error, &printed, false, Unknown, false),
            (Status::Error, &none, false, Unknown, false),
            (Status::Idle, &gone, false, Unknown, false),
            // a capture that lost the pane reads Idle; the pane check still catches it
            (Status::Idle, &none, false, Absent, true),
            // a launch holding its reservation has no pane yet
            (Status::Starting, &none, true, Absent, false),
            (Status::Stopped, &none, true, Absent, false),
        ];
        for (status, last_error, launching, existence, want) in cases {
            assert_eq!(
                is_terminated(status, last_error, launching, existence),
                want,
                "{status:?} {last_error:?} launching={launching} {existence:?}"
            );
        }
    }
}

#[cfg(test)]
mod daemon_route_tests {
    use super::{admit_terminal_attach, pick_trashed, row_from_snapshot};
    use crate::daemon::{SessionResponse, RUNTIME_PROTOCOL_VERSION};
    use axum::{routing::get, Json, Router};

    #[test]
    fn restore_resolves_only_trashed_rows() {
        let row = |id: &str, title: &str, trashed: bool| -> SessionResponse {
            serde_json::from_value(serde_json::json!({
                "id": id, "title": title, "project_path": "/p",
                "trashed_at": trashed.then_some("2026-01-01T00:00:00Z"),
            }))
            .unwrap()
        };
        let rows = [row("live1", "same", false), row("gone1", "same", true)];
        assert_eq!(pick_trashed(&rows, "same").unwrap().id, "gone1");
        let error = pick_trashed(&rows, "live1").unwrap_err();
        assert_eq!(error.to_string(), "No trashed session matching 'live1'");
    }

    #[tokio::test]
    async fn attach_only_retries_contention_before_selection() {
        use crate::daemon::{
            ApiErrorCode, DaemonClient, DaemonClientError, TerminalAttachQuery,
            RUNTIME_EPOCH_HEADER,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let attempts = Arc::new(AtomicUsize::new(0));
        let requests = attempts.clone();
        let app = Router::new().route(
            "/api/sessions/terminal-attach",
            get(move |headers: axum::http::HeaderMap| {
                let count = requests.fetch_add(1, Ordering::Relaxed);
                async move {
                    assert_eq!(headers[RUNTIME_EPOCH_HEADER], "original");
                    let code = match count {
                        0 => ApiErrorCode::AttachSelectionBusy,
                        1 => ApiErrorCode::RuntimeEpochMismatch,
                        2 => ApiErrorCode::LifecycleLocked,
                        _ => panic!("a selected Session must never be looked up again"),
                    };
                    (code.status(), code.header(), ())
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client =
            DaemonClient::new(&format!("http://{}", listener.local_addr().unwrap()), None).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let query = TerminalAttachQuery {
            identifier: "title".into(),
            profile: "test".into(),
        };
        let result = admit_terminal_attach(&client, &query, "original").await;
        assert!(matches!(
            result,
            Err(DaemonClientError::Status {
                code: Some(ApiErrorCode::RuntimeEpochMismatch),
                ..
            })
        ));
        assert_eq!(attempts.load(Ordering::Relaxed), 2);

        let result = admit_terminal_attach(&client, &query, "original").await;
        assert!(matches!(
            result,
            Err(DaemonClientError::Status {
                code: Some(ApiErrorCode::LifecycleLocked),
                ..
            })
        ));
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
        server.abort();
    }

    #[tokio::test]
    async fn row_read_fails_when_the_daemon_is_replaced_between_reads() {
        let app = Router::new()
            .route(
                "/api/runtime",
                get(|| async {
                    Json(serde_json::json!({
                        "protocol_version": RUNTIME_PROTOCOL_VERSION,
                        "epoch": "old",
                        "namespace": "n",
                        "tmux_socket": null,
                        "local_owner": true,
                        "profiles": ["default"],
                        "read_only": false,
                        "cityhall_mode": false,
                        "health": {"state": "healthy"},
                        "interaction_capabilities": {"mutations": true, "native_interaction": true},
                    }))
                }),
            )
            .route(
                "/api/runtime/snapshot",
                get(|| async {
                    Json(serde_json::json!({
                        "cursor": {"epoch": "new", "revision": 1},
                        "health": {"state": "healthy"},
                        "capabilities": {"mutations": true, "native_interaction": true},
                        "default_profile": "default",
                        "sessions": [{"id": "s1", "title": "t", "project_path": "/p"}],
                        "profiles": [],
                        "workspace_ordering": [],
                        "global_projects": [],
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = crate::daemon::DaemonClient::new(&format!("http://{address}"), None).unwrap();

        let result = row_from_snapshot(client, None, |rows| Ok(rows[0].clone())).await;
        assert!(result.is_err());
        server.abort();
    }
}
