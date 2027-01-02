use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

use aoe_daemon_client::runtime_read::{
    ProfileRead, ProjectRead, ProjectScope, SessionRead, SnapshotData, WireState, WireStatus,
};
use serde::Serialize;

use crate::cli::terminal_text;

use super::endpoint::{selected_profile_source, ProfileSource};
use super::validation::{component_healthy, freshness_observed, profile_component_healthy};
use super::{ReadFailure, ScopedCommand};
use crate::cli::group::GroupListArgs;
use crate::cli::list::{self, ListArgs, SessionJson, StateFilter, WorkspaceRepoJson, WorktreeJson};
use crate::cli::project::{ProjectListArgs, ScopeFilter};
use crate::cli::session::ShowArgs;
use crate::cli::status::{self, VERBOSE_GROUPS};

/// One rendered read: the text the command prints, and whether it printed the
/// human session table, which is the only place the update notice belongs.
#[derive(Debug)]
pub(crate) struct Projection {
    pub stdout: String,
    pub session_table: bool,
    pub stderr: Option<String>,
    pub exit: i32,
}

impl Projection {
    fn text(stdout: String) -> Self {
        Self {
            stdout,
            session_table: false,
            stderr: None,
            exit: 0,
        }
    }
}

pub(crate) fn evaluate(
    command: &ScopedCommand<'_>,
    snapshot: &SnapshotData,
    source: &super::endpoint::ReadRequestSource,
    local_home: Option<&Path>,
) -> Result<Projection, ReadFailure> {
    match command {
        ScopedCommand::List(args) => render_list(args, snapshot, source, local_home.is_some()),
        ScopedCommand::Status(args) => render_status(args, snapshot, source, local_home),
        ScopedCommand::Show(args) => render_show(args, snapshot, source),
        ScopedCommand::ListTrash => render_trash(snapshot, source).map(Projection::text),
        ScopedCommand::GroupList(args) => {
            render_groups(args, snapshot, source).map(Projection::text)
        }
        ScopedCommand::Profile => render_profiles(snapshot).map(Projection::text),
        ScopedCommand::ProjectList(args) => {
            render_projects(args, snapshot, source).map(Projection::text)
        }
    }
}

fn selected_profile<'a>(
    snapshot: &'a SnapshotData,
    source: &'a super::endpoint::ReadRequestSource,
) -> Result<(&'a str, &'a ProfileRead), ReadFailure> {
    let selected = match selected_profile_source(source) {
        ProfileSource::Explicit(value) => value,
        ProfileSource::Environment(value) => value.to_str().ok_or_else(|| {
            // Match clap's invalid-environment-profile exit status.
            ReadFailure::exit(2, "error: AGENT_OF_EMPIRES_PROFILE must be valid UTF-8\n")
        })?,
        ProfileSource::Default => match snapshot.default_profile.as_deref() {
            Some(value) => value,
            // A resolved but absent default is a user-state refusal.
            None => match &snapshot.resolved_default_profile {
                Some(name) => {
                    crate::session::validate_profile_name(name).map_err(|error| {
                        ReadFailure::exit(
                            1,
                            format!("Error: {}\n", terminal_text(&error.to_string())),
                        )
                    })?;
                    return Err(profile_absent("default_missing", name));
                }
                // Nothing was resolved, because resolving would have created
                // the profile this read has to stay out of.
                None => return Err(ReadFailure::post("default_missing")),
            },
        },
    };
    crate::session::validate_profile_name(selected).map_err(|error| {
        ReadFailure::exit(1, format!("Error: {}\n", terminal_text(&error.to_string())))
    })?;
    snapshot
        .profiles
        .iter()
        .find(|profile| {
            profile.name == selected || profile.aliases.iter().any(|alias| alias == selected)
        })
        .map(|profile| (selected, profile))
        .ok_or_else(|| profile_absent("profile_missing", selected))
}

/// Preserve the local CLI's profile-creation guidance and exit status.
fn profile_absent(code: &'static str, name: &str) -> ReadFailure {
    let name = terminal_text(name);
    ReadFailure::refuse(
        code,
        1,
        format!(
            "Error: Profile '{name}' does not exist. Create it with: aoe profile create {name}\n"
        ),
    )
}

/// Preserve the local resolver's sorted ambiguity candidates.
fn ambiguous_prefix(identifier: &str, candidates: &[&SessionRead]) -> ReadFailure {
    let mut lines: Vec<String> = candidates
        .iter()
        .map(|session| format!("  {} ({})", session.id, terminal_text(&session.title)))
        .collect();
    lines.sort();
    ReadFailure::refuse(
        "session_ambiguous",
        1,
        format!(
            "Error: Ambiguous session identifier {identifier:?} matches {} sessions:\n{}\n\
             Use a longer prefix or the full ID.\n",
            candidates.len(),
            lines.join("\n")
        ),
    )
}

fn render_list(
    args: &ListArgs,
    snapshot: &SnapshotData,
    source: &super::endpoint::ReadRequestSource,
    local_peer: bool,
) -> Result<Projection, ReadFailure> {
    let state = args.state;
    if args.all {
        if !component_healthy(&snapshot.health.global_enumeration) {
            return Err(unreadable("The profile registry"));
        }
        // Local empty-inventory output precedes JSON formatting.
        if !snapshot.profiles.iter().any(|profile| profile.listed) {
            return Ok(Projection::text("No profiles found.\n".into()));
        }
        let mut stderr = String::new();
        if args.json {
            let systemd_active = local_peer && list::systemd_scopes_active();
            let mut rows = Vec::new();
            for profile in snapshot.profiles.iter().filter(|profile| profile.listed) {
                if !profile_sessions_healthy(profile) {
                    _ = writeln!(
                        stderr,
                        "warning: profile '{}': unavailable for this listing",
                        terminal_text(&profile.name)
                    );
                    continue;
                }
                for session in sessions_for_profile(snapshot, &profile.name)
                    .filter(|session| matches_state(session.state, state))
                {
                    rows.push(session_json(session, &profile.name, systemd_active)?);
                }
            }
            let incomplete = !stderr.is_empty();
            if incomplete {
                stderr.push_str("Error: the listing is incomplete\n");
            }
            return Ok(Projection {
                stdout: json_lines(&rows)?,
                session_table: false,
                stderr: incomplete.then_some(stderr),
                exit: i32::from(incomplete),
            });
        }
        let show_state = state == StateFilter::All;
        let mut output = String::new();
        let mut total = 0usize;
        for profile in snapshot.profiles.iter().filter(|profile| profile.listed) {
            if !profile_sessions_healthy(profile) {
                _ = writeln!(
                    stderr,
                    "warning: profile '{}': unavailable for this listing",
                    terminal_text(&profile.name)
                );
                continue;
            }
            let sessions: Vec<&SessionRead> = sessions_for_profile(snapshot, &profile.name)
                .filter(|session| matches_state(session.state, state))
                .collect();
            // Empty profiles have no banner.
            if sessions.is_empty() {
                continue;
            }
            output.push_str(&format!(
                "\n═══ Profile: {} ═══\n\n",
                terminal_text(&profile.name)
            ));
            output.push_str(&list::table_header(show_state));
            for (session, depth) in tree_order(&sessions) {
                output.push_str(&list::table_row(
                    &list::table_title(&terminal_text(&session.title), depth),
                    &terminal_text(&session.group_path),
                    &terminal_text(&session.project_path),
                    show_state.then(|| session.state.as_str()),
                    &session.id,
                ));
            }
            output.push_str(&format!("({} sessions)\n", sessions.len()));
            total += sessions.len();
        }
        output.push_str(&format!(
            "\n═══════════════════════════════════════\nTotal: {total} sessions across {} profiles\n",
            snapshot.profiles.iter().filter(|profile| profile.listed).count()
        ));
        return Ok(Projection {
            stdout: output,
            session_table: false,
            stderr: (!stderr.is_empty()).then_some(stderr),
            exit: 0,
        });
    }

    let (profile_name, profile) = selected_profile(snapshot, source)?;
    let sessions: Vec<&SessionRead> = sessions_for_profile(snapshot, &profile.name)
        .filter(|session| matches_state(session.state, state))
        .collect();
    require_selected_profile_health(snapshot, profile, profile_name)?;

    if args.json {
        let systemd_active = local_peer && list::systemd_scopes_active();
        let rows: Vec<SessionJson> = sessions
            .iter()
            .map(|session| session_json(session, profile_name, systemd_active))
            .collect::<Result<_, _>>()?;
        return json_lines(&rows).map(Projection::text);
    }
    if sessions.is_empty() {
        let profile_name = terminal_text(profile_name);
        return Ok(Projection::text(format!(
            "No sessions found in profile '{profile_name}'.\n"
        )));
    }
    let show_state = state == StateFilter::All;
    let mut output = format!("Profile: {}\n\n", terminal_text(profile_name));
    output.push_str(&list::table_header(show_state));
    for (session, depth) in tree_order(&sessions) {
        output.push_str(&list::table_row(
            &list::table_title(&terminal_text(&session.title), depth),
            &terminal_text(&session.group_path),
            &terminal_text(&session.project_path),
            show_state.then(|| session.state.as_str()),
            &session.id,
        ));
    }
    output.push_str(&format!("\nTotal: {} sessions\n", sessions.len()));
    Ok(Projection {
        stdout: output,
        session_table: true,
        stderr: None,
        exit: 0,
    })
}

fn matches_state(state: WireState, filter: StateFilter) -> bool {
    match filter {
        StateFilter::All => true,
        StateFilter::Live => state == WireState::Live,
        StateFilter::Trashed => state == WireState::Trashed,
    }
}

/// The same walk the local listing performs, over the same rows.
fn tree_order<'a>(sessions: &'a [&'a SessionRead]) -> Vec<(&'a SessionRead, usize)> {
    list::nest_order(
        sessions,
        |session| session.id.as_str(),
        |session| session.parent_session_id.as_deref(),
    )
    .into_iter()
    .map(|(index, depth)| (sessions[index], depth))
    .collect()
}

/// The local `aoe list --json` row, filled from a snapshot. The timestamps are
/// parsed back to instants so the serializer spells them the way the local
/// command's own `Timestamp` fields do.
fn session_json(
    session: &SessionRead,
    profile: &str,
    systemd_active: bool,
) -> Result<SessionJson, ReadFailure> {
    Ok(SessionJson {
        id: session.id.clone(),
        title: session.title.clone(),
        path: session.project_path.clone(),
        group: session.group_path.clone(),
        tool: session.tool.clone(),
        command: session.command.clone(),
        profile: profile.to_string(),
        status: session_status(session.status).as_str(),
        state: session.state.as_str(),
        created_at: wire_instant_at(&session.created_at)?,
        trashed_at: wire_instant(session.trashed_at.as_deref())?,
        archived_at: wire_instant(session.archived_at.as_deref())?,
        ignored_at: wire_instant(session.ignored_at.as_deref())?,
        snoozed_until: wire_instant(session.active_snoozed_until.as_deref())?,
        pinned_at: wire_instant(session.pinned_at.as_deref())?,
        workspace_repos: session
            .workspace_repos
            .iter()
            .map(|repository| WorkspaceRepoJson {
                name: repository.name.clone(),
                source_path: repository.source_path.clone(),
                branch: repository.branch.clone(),
            })
            .collect(),
        worktree: session.worktree.as_ref().map(|worktree| WorktreeJson {
            branch: worktree.branch.clone(),
            main_repo_path: worktree.main_repo_path.clone(),
            managed_by_aoe: worktree.managed_by_aoe,
            base_branch: worktree.base_branch.clone(),
        }),
        parent_session_id: session.parent_session_id.clone(),
        systemd_unit: (systemd_active
            && session.state.as_str() == "live"
            && crate::process::systemd::has_process(session_status(session.status)))
        .then(|| crate::process::systemd::unit_glob(&session.id)),
    })
}

fn wire_instant(value: Option<&str>) -> Result<Option<crate::time::Timestamp>, ReadFailure> {
    value
        .map(|value| {
            crate::time::Timestamp::parse_rfc3339(value)
                .map_err(|_| ReadFailure::post("schema_invalid"))
        })
        .transpose()
}

fn wire_instant_at(value: &str) -> Result<crate::time::Timestamp, ReadFailure> {
    crate::time::Timestamp::parse_rfc3339(value).map_err(|_| ReadFailure::post("schema_invalid"))
}

fn render_status(
    args: &crate::cli::status::StatusArgs,
    snapshot: &SnapshotData,
    source: &super::endpoint::ReadRequestSource,
    local_home: Option<&Path>,
) -> Result<Projection, ReadFailure> {
    let (profile_name, profile) = selected_profile(snapshot, source)?;
    let sessions: Vec<&SessionRead> = sessions_for_profile(snapshot, &profile.name).collect();
    require_selected_profile_health(snapshot, profile, profile_name)?;
    if !freshness_observed(&snapshot.status_freshness) {
        return Err(ReadFailure::post("freshness_unavailable"));
    }
    let counts = status::count_statuses(
        sessions
            .iter()
            .map(|session| session_status(session.status)),
    );
    if args.json {
        return render_json(Ok(status::status_json(&counts))).map(Projection::text);
    }
    if args.quiet {
        return Ok(Projection::text(format!("{}\n", counts.waiting)));
    }
    if sessions.is_empty() {
        let profile_name = terminal_text(profile_name);
        return Ok(Projection::text(format!(
            "No sessions in profile '{profile_name}'.\n"
        )));
    }
    if args.verbose {
        let mut output = String::new();
        for (label, symbol, status) in VERBOSE_GROUPS {
            let rows: Vec<(Cow<'_, str>, Cow<'_, str>, String)> = sessions
                .iter()
                .filter(|session| session_status(session.status) == status)
                .map(|session| {
                    (
                        terminal_text(&session.title),
                        terminal_text(&session.tool),
                        collapse_home(&terminal_text(&session.project_path), local_home),
                    )
                })
                .collect();
            output.push_str(&status::verbose_group(label, symbol, &rows));
        }
        output.push_str(&format!(
            "Total: {} sessions in profile '{profile_name}'\n",
            counts.total,
            profile_name = terminal_text(profile_name),
        ));
        return Ok(Projection {
            stdout: output,
            session_table: true,
            stderr: None,
            exit: 0,
        });
    }
    let summary = if counts.stopped > 0 {
        format!(
            "{} waiting • {} running • {} idle • {} stopped\n",
            counts.waiting, counts.running, counts.idle, counts.stopped
        )
    } else {
        format!(
            "{} waiting • {} running • {} idle\n",
            counts.waiting, counts.running, counts.idle
        )
    };
    Ok(Projection {
        stdout: summary,
        session_table: true,
        stderr: None,
        exit: 0,
    })
}

fn render_show(
    args: &ShowArgs,
    snapshot: &SnapshotData,
    source: &super::endpoint::ReadRequestSource,
) -> Result<Projection, ReadFailure> {
    let (profile_name, profile) = selected_profile(snapshot, source)?;
    require_selected_profile_health(snapshot, profile, profile_name)?;
    if !freshness_observed(&snapshot.status_freshness) {
        return Err(ReadFailure::post("freshness_unavailable"));
    }
    let sessions: Vec<&SessionRead> = sessions_for_profile(snapshot, &profile.name).collect();
    let identifier = match args.identifier() {
        Some(identifier) => identifier.to_string(),
        None => tmux_session_id(&sessions)?,
    };
    let session = find_session(&sessions, &identifier)?;

    if args.json {
        #[derive(Serialize)]
        struct ShowJson<'a> {
            id: String,
            title: String,
            default_name: bool,
            path: String,
            group: String,
            tool: String,
            command: String,
            status: &'static str,
            state: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            trashed_at: Option<crate::time::Timestamp>,
            #[serde(skip_serializing_if = "Option::is_none")]
            archived_at: Option<crate::time::Timestamp>,
            #[serde(skip_serializing_if = "Option::is_none")]
            snoozed_until: Option<crate::time::Timestamp>,
            #[serde(skip_serializing_if = "Option::is_none")]
            pinned_at: Option<crate::time::Timestamp>,
            #[serde(skip_serializing_if = "Option::is_none")]
            agent_session_id: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            parent_session_id: Option<String>,
            profile: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            recovery: Option<&'a crate::session::SessionRecovery>,
            #[serde(skip_serializing_if = "Option::is_none")]
            base_branch_override: Option<String>,
            diff_base_generation: u64,
            workspace_repos: Vec<ShowRepoJson>,
        }
        #[derive(Serialize)]
        struct ShowRepoJson {
            name: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            base_branch_override: Option<String>,
            diff_base_generation: u64,
        }
        return json_lines(&ShowJson {
            id: session.id.clone(),
            title: session.title.clone(),
            default_name: crate::session::civilizations::is_default_civ_name(&session.title),
            path: session.project_path.clone(),
            group: session.group_path.clone(),
            tool: session.tool.clone(),
            command: session.command.clone(),
            status: session_status(session.status).as_str(),
            state: session.state.as_str(),
            trashed_at: wire_instant(session.trashed_at.as_deref())?,
            archived_at: wire_instant(session.archived_at.as_deref())?,
            snoozed_until: wire_instant(session.active_snoozed_until.as_deref())?,
            pinned_at: wire_instant(session.pinned_at.as_deref())?,
            agent_session_id: session.agent_session_id.clone(),
            parent_session_id: session.parent_session_id.clone(),
            profile: profile_name.to_string(),
            recovery: session.recovery.as_ref(),
            base_branch_override: session.base_branch_override.clone(),
            diff_base_generation: session.diff_base_generation,
            workspace_repos: session
                .workspace_repos
                .iter()
                .map(|repo| ShowRepoJson {
                    name: repo.name.clone(),
                    base_branch_override: repo.base_branch_override.clone(),
                    diff_base_generation: repo.diff_base_generation,
                })
                .collect(),
        })
        .map(Projection::text);
    }

    let mut output = format!(
        "Session: {}\n  ID:      {}\n  Path:    {}\n  Group:   {}\n  Tool:    {}\n  Command: {}\n  Status:  {}\n",
        terminal_text(&session.title),
        session.id,
        terminal_text(&session.project_path),
        terminal_text(&session.group_path),
        terminal_text(&session.tool),
        terminal_text(&session.command),
        session_status(session.status).wire_str()
    );
    let timestamp = match session.state {
        WireState::Live => None,
        WireState::Archived => Some(
            session
                .archived_at
                .as_deref()
                .expect("validated archived timestamp"),
        ),
        WireState::Trashed => Some(
            session
                .trashed_at
                .as_deref()
                .expect("validated trashed timestamp"),
        ),
    };
    if let Some(timestamp) = timestamp {
        let timestamp = wire_instant_at(timestamp)?;
        _ = writeln!(
            output,
            "  State:   {} ({})",
            session.state.as_str(),
            timestamp.to_rfc3339()
        );
    }
    output.push_str(&format!("  Profile: {}\n", terminal_text(profile_name)));
    if let Some(recovery) = &session.recovery {
        _ = writeln!(
            output,
            "  Diagnostic: {}\n  Observed runtime: {}",
            terminal_text(&recovery.diagnostic),
            recovery.runtime.description()
        );
        if let Some(evidence) = recovery.evidence {
            let scope = match evidence.blocking_scope {
                Some(crate::session::ErrorBlockingScope::Operation) => "operation",
                Some(crate::session::ErrorBlockingScope::Runtime) => "runtime",
                None => "unknown",
            };
            _ = writeln!(
                output,
                "  Operation: {:?}\n  Blocking scope: {scope}",
                evidence.operation
            );
            if let Some(code) = evidence.reported_code {
                _ = writeln!(output, "  Reported code: {code}");
            }
        }
        if recovery.work_in_progress {
            output.push_str("  Agent work is ongoing; no concurrent retry is authorized.\n");
        }
        if let Some(uncertainty) = recovery.uncertainty.as_deref() {
            _ = writeln!(output, "  Uncertainty: {}", terminal_text(uncertainty));
        }
        _ = writeln!(
            output,
            "  Recovery: {}\n  Server-authorized actions:",
            terminal_text(&recovery.guidance)
        );
        for (label, allowed) in [
            ("Attach existing runtime", recovery.actions.attach),
            (
                "Retry operation with explicit input",
                recovery.actions.retry_operation,
            ),
            ("Restart same conversation", recovery.actions.restart_same),
            ("Stop owned runtime", recovery.actions.stop),
            ("Launch without AoE restore flags", recovery.actions.fresh),
        ] {
            let availability = if allowed { "available" } else { "unavailable" };
            _ = writeln!(output, "    {label}: {availability}");
        }
    }
    if let Some(parent_id) = &session.parent_session_id {
        // A purged parent can leave a dangling id.
        let line = match sessions.iter().find(|candidate| &candidate.id == parent_id) {
            Some(parent) => format!("  Parent:  {} ({parent_id})", terminal_text(&parent.title)),
            None => format!("  Parent:  {parent_id}"),
        };
        output.push_str(&format!("{line}\n"));
    }
    let children: Vec<&&SessionRead> = sessions
        .iter()
        .filter(|candidate| candidate.parent_session_id.as_deref() == Some(session.id.as_str()))
        .collect();
    if !children.is_empty() {
        output.push_str("  Children:\n");
        for child in children {
            output.push_str(&format!(
                "    {} ({})\n",
                terminal_text(&child.title),
                child.id
            ));
        }
    }
    Ok(Projection::text(output))
}

/// `aoe session show` with no identifier names the session whose agent pane is
/// the one this command runs in, as the local path has always done. The
/// refusals are the operator's own sentences, not internal codes: either the
/// command is not running inside tmux, or the tmux session it is in belongs to
/// no session this profile knows.
fn tmux_session_id(sessions: &[&SessionRead]) -> Result<String, ReadFailure> {
    let name = std::env::var("TMUX_PANE")
        .ok()
        .and_then(|_| crate::tmux::get_current_session_name())
        .ok_or_else(|| {
            ReadFailure::refuse(
                super::RENDERER_INTERNAL,
                1,
                "Error: Not in a tmux session. Specify a session ID or run inside tmux.\n",
            )
        })?;
    sessions
        .iter()
        .find(|session| crate::tmux::agent_session_belongs_to(&name, &session.id))
        .map(|session| session.id.clone())
        .ok_or_else(|| {
            ReadFailure::refuse(
                super::RENDERER_INTERNAL,
                1,
                "Error: Current tmux session is not an Agent of Empires session\n",
            )
        })
}

fn find_session<'a>(
    sessions: &[&'a SessionRead],
    identifier: &str,
) -> Result<&'a SessionRead, ReadFailure> {
    // One pass each, and a `Vec` only in the arm whose refusal has to name
    // every candidate it found.
    let mut exact = sessions
        .iter()
        .copied()
        .filter(|session| session.id == identifier);
    if let Some(only) = exact.next() {
        if exact.next().is_none() {
            return Ok(only);
        }
    }
    let prefix: Vec<&SessionRead> = sessions
        .iter()
        .copied()
        .filter(|session| session.id.starts_with(identifier))
        .collect();
    if !prefix.is_empty() {
        return match prefix.as_slice() {
            [only] => Ok(*only),
            _ => Err(ambiguous_prefix(identifier, &prefix)),
        };
    }
    // The local resolver takes the **first** title match and the first
    // project-path match, so this does too. Taking the first makes the rule
    // order-dependent, which is a real wart in a long-standing command; it is
    // reproduced rather than fixed here on purpose, because a transport that
    // resolved a duplicated title differently would refuse a command the user
    // can already run. An ambiguous id *prefix* is refused on both sides, which
    // is the one case the local command calls ambiguous.
    if let Some(session) = sessions
        .iter()
        .copied()
        .find(|session| session.title == identifier)
    {
        return Ok(session);
    }
    if let Some(session) = sessions
        .iter()
        .copied()
        .find(|session| session.project_path == identifier)
    {
        return Ok(session);
    }
    // Preserve the local CLI's user-state refusal.
    Err(ReadFailure::refuse(
        "session_missing",
        1,
        format!("Error: Session not found: {}\n", terminal_text(identifier)),
    ))
}

fn render_trash(
    snapshot: &SnapshotData,
    source: &super::endpoint::ReadRequestSource,
) -> Result<String, ReadFailure> {
    let (profile_name, profile) = selected_profile(snapshot, source)?;
    let sessions: Vec<&SessionRead> = sessions_for_profile(snapshot, &profile.name)
        .filter(|session| session.state == WireState::Trashed)
        .collect();
    require_selected_profile_health(snapshot, profile, profile_name)?;
    if sessions.is_empty() {
        return Ok("Trash is empty.\n".into());
    }
    let mut output = format!(
        "Trashed sessions in profile '{}':\n",
        terminal_text(profile_name)
    );
    for session in sessions {
        let timestamp = wire_instant_at(
            session
                .trashed_at
                .as_deref()
                .expect("validated trashed timestamp"),
        )?;
        _ = writeln!(
            output,
            "  {}  {}  (trashed {})",
            session.id,
            terminal_text(&session.title),
            timestamp.to_rfc3339()
        );
    }
    Ok(output)
}

fn render_groups(
    args: &GroupListArgs,
    snapshot: &SnapshotData,
    source: &super::endpoint::ReadRequestSource,
) -> Result<String, ReadFailure> {
    let (profile_name, profile) = selected_profile(snapshot, source)?;
    let sessions: Vec<&SessionRead> = sessions_for_profile(snapshot, &profile.name).collect();
    require_selected_profile_health(snapshot, profile, profile_name)?;
    if args.json() {
        #[derive(Serialize)]
        struct GroupJson {
            name: String,
            path: String,
            session_count: usize,
            children: Vec<String>,
        }
        let groups: Vec<GroupJson> = profile
            .groups
            .iter()
            .map(|group| GroupJson {
                name: group.name.clone(),
                path: group.path.clone(),
                session_count: sessions
                    .iter()
                    .filter(|session| session.group_path == group.path)
                    .count(),
                children: group.children.clone(),
            })
            .collect();
        return json_lines(&groups);
    }
    if profile.groups.is_empty() {
        return Ok("No groups found.\nCreate one with: aoe group create <name>\n".into());
    }
    let mut output = String::from("Groups:\n\n");
    for group in &profile.groups {
        let count = sessions
            .iter()
            .filter(|session| session.group_path == group.path)
            .count();
        let depth = group.path.matches('/').count();
        output.push_str(&format!(
            "{}• {} ({} sessions)\n",
            "  ".repeat(depth),
            terminal_text(&group.name),
            count
        ));
    }
    output.push_str(&format!("\nTotal: {} groups\n", profile.groups.len()));
    Ok(output)
}

/// Profile listing requires global enumeration, not per-profile data or project registries.
fn render_profiles(snapshot: &SnapshotData) -> Result<String, ReadFailure> {
    if !component_healthy(&snapshot.health.global_enumeration) {
        return Err(unreadable("The profile registry"));
    }
    if !snapshot.profiles.iter().any(|profile| profile.listed) {
        return Ok(
            "No profiles found.\nRun 'aoe' to create the first profile automatically.\n".into(),
        );
    }
    // Picker order, the way a local `aoe profile` prints: alphabetical with a
    // profile named `default` last. The wire carries the plain alphabetical
    // enumeration, which `aoe list --all` prints and must not change, so the
    // human order is applied here rather than to the shared list.
    let mut names: Vec<&str> = snapshot
        .profiles
        .iter()
        .filter(|profile| profile.listed)
        .map(|profile| profile.name.as_str())
        .collect();
    names.sort_by(|a, b| crate::session::profile_display_order(a, b));
    let mut output = String::from("Profiles:\n");
    for name in names {
        let display_name = terminal_text(name);
        if snapshot.default_profile.as_deref() == Some(name) {
            output.push_str(&format!("  * {display_name} (default)\n"));
        } else {
            output.push_str(&format!("    {display_name}\n"));
        }
    }
    output.push_str(&format!(
        "\nTotal: {} profiles\n",
        snapshot
            .profiles
            .iter()
            .filter(|profile| profile.listed)
            .count()
    ));
    Ok(output)
}

fn render_projects(
    args: &ProjectListArgs,
    snapshot: &SnapshotData,
    source: &super::endpoint::ReadRequestSource,
) -> Result<String, ReadFailure> {
    let scope = args.scope();
    let projects: Vec<ProjectRead> = match scope {
        ScopeFilter::Global => {
            if !component_healthy(&snapshot.health.global_metadata) {
                return Err(unreadable("The global project registry"));
            }
            snapshot.global_projects.clone()
        }
        ScopeFilter::Profile => {
            let (name, profile) = selected_profile(snapshot, source)?;
            if !profile_component_healthy(&profile.health.metadata) {
                return Err(unreadable(&format!(
                    "The project registry for profile '{name}'"
                )));
            }
            profile.projects.clone()
        }
        ScopeFilter::All => {
            let (_, profile) = selected_profile(snapshot, source)?;
            // Registered profile entries shadow globals by daemon-computed identity, in local order.
            // Never resolve a remote path on the client's filesystem.
            let mut merged: Vec<ProjectRead> = Vec::new();
            let mut index_of: HashMap<String, usize> = HashMap::new();
            for project in snapshot
                .global_projects
                .iter()
                .chain(profile.projects.iter())
            {
                if !project.registered {
                    continue;
                }
                match index_of.get(&project.merge_key) {
                    // Profile shadows global on a collision, and only a profile
                    // row shadows: a second global row for a path the global
                    // registry already names is a duplicate the local merge
                    // drops, not one that replaces the first. Either way the
                    // key is the one the index already holds, so it still
                    // points at the surviving row.
                    Some(&index) if matches!(project.scope, ProjectScope::Profile) => {
                        merged[index] = project.clone();
                    }
                    Some(_) => {}
                    None => {
                        index_of.insert(project.merge_key.clone(), merged.len());
                        merged.push(project.clone());
                    }
                }
            }
            merged
        }
    };
    let projects: Vec<ProjectRead> = projects
        .into_iter()
        .filter(|project| project.registered)
        .collect();
    if args.json() {
        #[derive(Serialize)]
        struct ProjectJson {
            name: String,
            path: String,
            scope: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            default_base_branch: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            default_tool: Option<String>,
        }
        let rows: Vec<ProjectJson> = projects
            .iter()
            .map(|project| ProjectJson {
                name: project.name.clone(),
                path: project.path.clone(),
                scope: project_scope_name(project.scope),
                default_base_branch: project.default_base_branch.clone(),
                default_tool: project.default_tool.clone(),
            })
            .collect();
        return json_lines(&rows);
    }
    if projects.is_empty() {
        return Ok("No projects registered.\nAdd one with: aoe project add <path>\n".into());
    }
    let mut output = String::from("Projects:\n\n");
    for project in &projects {
        output.push_str(&format!(
            "  • {} [{}]  {}\n",
            terminal_text(&project.name),
            project_scope_name(project.scope),
            terminal_text(&project.path)
        ));
        if let Some(branch) = &project.default_base_branch {
            output.push_str(&format!("      base branch: {}\n", terminal_text(branch)));
        }
        if let Some(tool) = &project.default_tool {
            output.push_str(&format!("      default tool: {}\n", terminal_text(tool)));
        }
    }
    let count = projects.len();
    output.push_str(&format!(
        "\nTotal: {} {}\n",
        count,
        if count == 1 { "project" } else { "projects" }
    ));
    Ok(output)
}

fn sessions_for_profile<'a>(
    snapshot: &'a SnapshotData,
    profile: &'a str,
) -> impl Iterator<Item = &'a SessionRead> + use<'a> {
    snapshot
        .sessions
        .iter()
        .filter(move |session| session.profile == profile)
}

/// One profile the store could not be read from, refused the way the local
/// command refuses it: exit 1, and the operator's own sentence naming the
/// profile. The local path is the oracle for a user's own wording, so the
/// sentence is built from there and only prefixed and newline-terminated
/// here, which is what `main` does to the local copy. A state refusal rather
/// than a wire one, so it is not a `daemon read: <code>`.
fn profile_unreadable(name: &str) -> ReadFailure {
    ReadFailure::refuse(
        "health_degraded",
        1,
        format!(
            "Error: {}\n",
            crate::cli::list::unreadable_profile_message(&terminal_text(name))
        ),
    )
}

/// The same refusal for a global component the read rests on, named as the
/// thing it is rather than dressed up as a profile.
fn unreadable(component: &str) -> ReadFailure {
    let component = terminal_text(component);
    ReadFailure::refuse(
        "health_degraded",
        1,
        format!(
            "Error: {component} could not be read, so the answer would be incomplete.\n\
             Fix the app data directory, then run the command again.\n"
        ),
    )
}

fn profile_sessions_healthy(profile: &ProfileRead) -> bool {
    profile_component_healthy(&profile.health.profile_enumeration)
        && profile_component_healthy(&profile.health.profile_data)
}

/// Session projections require the profile inventory, groups and cached sessions.
fn require_selected_profile_health(
    snapshot: &SnapshotData,
    profile: &ProfileRead,
    display_name: &str,
) -> Result<(), ReadFailure> {
    if !component_healthy(&snapshot.health.global_enumeration) {
        return Err(unreadable("The profile registry"));
    }
    if !profile_sessions_healthy(profile) {
        return Err(profile_unreadable(display_name));
    }
    Ok(())
}

fn json_lines<T: Serialize>(value: &T) -> Result<String, ReadFailure> {
    render_json(serde_json::to_string_pretty(value))
}

fn render_json(rendered: serde_json::Result<String>) -> Result<String, ReadFailure> {
    rendered
        .map(|value| format!("{value}\n"))
        .map_err(|_| ReadFailure::exit(1, super::read_sentence(super::RENDERER_INTERNAL)))
}

/// The local verbose listing collapses a path under the owner's home, and only
/// that listing does. A read from another host has no home to collapse
/// against, so the value passes through untouched.
fn collapse_home(value: &str, home: Option<&Path>) -> String {
    match home {
        Some(home) => crate::util::collapse_home(value, &home.to_string_lossy()),
        None => value.to_string(),
    }
}

fn project_scope_name(scope: ProjectScope) -> &'static str {
    match scope {
        ProjectScope::Global => "global",
        ProjectScope::Profile => "profile",
    }
}

fn session_status(status: WireStatus) -> crate::session::Status {
    use crate::session::Status;

    match status {
        WireStatus::Running => Status::Running,
        WireStatus::Waiting => Status::Waiting,
        WireStatus::Idle => Status::Idle,
        WireStatus::Unknown => Status::Unknown,
        WireStatus::Stopped => Status::Stopped,
        WireStatus::Error => Status::Error,
        WireStatus::Starting => Status::Starting,
        WireStatus::Deleting => Status::Deleting,
        WireStatus::Creating => Status::Creating,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::runtime_read::endpoint::ReadRequestSource;
    use aoe_daemon_client::runtime_read::{
        ComponentHealth, Cursor, GroupRead, HealthCode, ProfileHealth, SnapshotHealth,
        StatusFreshness,
    };
    use std::collections::BTreeMap;
    use std::ffi::OsString;

    fn health() -> ProfileHealth {
        ProfileHealth {
            profile_enumeration: ComponentHealth::Healthy,
            metadata: ComponentHealth::Healthy,
            profile_data: ComponentHealth::Healthy,
        }
    }

    fn session(id: &str, status: WireStatus) -> SessionRead {
        SessionRead {
            base_branch_override: None,
            diff_base_generation: 0,
            id: id.into(),
            title: id.into(),
            project_path: "/repo".into(),
            group_path: String::new(),
            tool: "tool".into(),
            command: String::new(),
            profile: "main".into(),
            status,
            state: WireState::Live,
            created_at: "2026-01-01T00:00:00Z".into(),
            last_accessed_at: None,
            idle_entered_at: None,
            last_error: None,
            last_error_evidence: None,
            recovery: None,
            archived_at: None,
            ignored_at: None,
            trashed_at: None,
            active_snoozed_until: None,
            pinned_at: None,
            agent_session_id: None,
            parent_session_id: None,
            has_worktree_info: false,
            has_managed_worktree: false,
            worktree: None,
            workspace_repos: vec![],
        }
    }

    fn snapshot(sessions: Vec<SessionRead>) -> SnapshotData {
        let profile = ProfileRead {
            name: "main".into(),
            listed: true,
            aliases: vec![],
            groups: vec![],
            projects: vec![],
            health: health(),
        };
        SnapshotData {
            namespace: "debug:agent-of-empires-dev".into(),
            cursor: Cursor {
                epoch: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
                revision: 1,
            },
            health: SnapshotHealth {
                global_enumeration: ComponentHealth::Healthy,
                global_metadata: ComponentHealth::Healthy,
                profiles: BTreeMap::from([("main".into(), health())]),
            },
            default_profile: Some("main".into()),
            resolved_default_profile: Some("main".into()),
            profiles: vec![profile],
            sessions,
            global_projects: vec![],
            status_freshness: StatusFreshness::Observed {
                revision: 1,
                observed_at: "2026-01-01T00:00:00Z".into(),
            },
        }
    }

    fn source() -> ReadRequestSource {
        ReadRequestSource {
            explicit_url: None,
            env_url: None,
            token: None,
            explicit_profile: Some("main".into()),
            env_profile: Some(OsString::from("ignored")),
        }
    }

    #[test]
    fn show_preserves_parent_children_and_orphan_relationships() {
        let parent = session("parent", WireStatus::Idle);
        let mut child = session("child", WireStatus::Idle);
        child.parent_session_id = Some("parent".into());
        let mut orphan = session("orphan", WireStatus::Idle);
        orphan.parent_session_id = Some("gone".into());
        let value = snapshot(vec![parent, child, orphan]);
        for (id, expected) in [
            ("parent", "  Children:\n    child (child)\n"),
            ("child", "  Parent:  parent (parent)\n"),
            ("orphan", "  Parent:  gone\n"),
        ] {
            let shown = render_show(
                &ShowArgs {
                    identifier: Some(id.into()),
                    json: false,
                },
                &value,
                &source(),
            )
            .unwrap();
            assert!(shown.stdout.ends_with(expected), "{}", shown.stdout);
        }
    }

    mod instance_projection_tests {
        use super::*;
        use crate::session::{Instance, Status};

        #[test]
        fn daemon_wire_and_cli_agree_on_every_status() {
            let mut inst = Instance::new("status", "/repo");
            // Archived rows preserve Idle and Unknown without consulting pane detection.
            inst.archived_at = Some(inst.created_at);
            for status in [
                Status::Running,
                Status::Waiting,
                Status::Idle,
                Status::Unknown,
                Status::Stopped,
                Status::Error,
                Status::Starting,
                Status::Deleting,
                Status::Creating,
            ] {
                inst.status = status;
                let wire = crate::server::runtime_ws::session_read(&inst);
                let encoded = serde_json::to_value(wire.status).unwrap();
                // Check the spelling independently: opposite swaps in the mappings could cancel.
                assert_eq!(encoded, status.wire_str());
                let decoded = serde_json::from_value(encoded).unwrap();
                assert_eq!(session_status(decoded), status);
            }
        }

        fn session_json(inst: &Instance, profile: &str, systemd_active: bool) -> SessionJson {
            let mut wire = crate::server::runtime_ws::session_read(inst);
            wire.profile = "main".into();
            let listed = super::session_json(&wire, profile, systemd_active).unwrap();
            let value = snapshot(vec![wire]);
            let shown = render_show(
                &ShowArgs {
                    identifier: Some(inst.id.clone()),
                    json: true,
                },
                &value,
                &source(),
            )
            .unwrap();
            let shown: serde_json::Value = serde_json::from_str(&shown.stdout).unwrap();
            let listed_value = serde_json::to_value(&listed).unwrap();
            for key in [
                "state",
                "trashed_at",
                "archived_at",
                "snoozed_until",
                "pinned_at",
                "parent_session_id",
            ] {
                assert_eq!(shown.get(key), listed_value.get(key), "{key}");
            }
            listed
        }

        #[test]
        fn session_json_reports_state_and_only_the_timestamps_that_apply() {
            let plain = Instance::new("z", "/repo");
            let json = session_json(&plain, "p", false);
            assert_eq!(json.state, "live");
            let serialized = serde_json::to_string(&json).unwrap();
            assert!(!serialized.contains("trashed_at"));
            assert!(!serialized.contains("archived_at"));
            assert!(serialized.contains("\"state\":\"live\""));

            let mut archived = Instance::new("z", "/repo");
            archived.archive();
            let json = session_json(&archived, "p", false);
            assert_eq!(json.state, "archived");
            assert!(json.archived_at.is_some());
            assert!(json.trashed_at.is_none());

            let mut trashed = Instance::new("z", "/repo");
            trashed.trash();
            let json = session_json(&trashed, "p", false);
            assert_eq!(json.state, "trashed");
            assert!(json.trashed_at.is_some());
            assert!(json.archived_at.is_none());
        }
    }

    #[test]
    fn human_projections_strip_controls_without_changing_json_values() {
        use clap::Parser;

        let text = "café\x1b]52;c;c2VjcmV0\x07\r\nforged\t\u{7f}\u{85}\u{9b}";
        let mut parent = session("parent", WireStatus::Running);
        parent.title = text.into();
        parent.tool = text.into();
        parent.command = text.into();
        parent.group_path = text.into();
        parent.project_path = format!("/{text}");
        let mut child = session("parent-child", WireStatus::Running);
        child.title = text.into();
        child.parent_session_id = Some(parent.id.clone());
        let mut trashed = session("trashed", WireStatus::Stopped);
        trashed.title = text.into();
        trashed.state = WireState::Trashed;
        trashed.trashed_at = Some("2026-01-01T00:00:00Z".into());
        let mut foreign = session("foreign", WireStatus::Idle);
        foreign.profile = text.into();
        let mut value = snapshot(vec![parent, child, trashed, foreign]);
        value.profiles.push(ProfileRead {
            name: text.into(),
            listed: true,
            aliases: vec![],
            groups: vec![],
            projects: vec![],
            health: health(),
        });
        value.profiles[0].groups.push(GroupRead {
            name: text.into(),
            path: text.into(),
            children: vec![],
        });
        value.global_projects.push(ProjectRead {
            name: text.into(),
            path: format!("/{text}"),
            merge_key: "owned-project".into(),
            scope: ProjectScope::Global,
            default_base_branch: Some(text.into()),
            default_tool: None,
            registered: true,
        });
        let cases: &[&[&str]] = &[
            &["aoe", "list"],
            &["aoe", "list", "--all"],
            &["aoe", "status", "--verbose"],
            &["aoe", "session", "show", "parent"],
            &["aoe", "session", "show", "parent-child"],
            &["aoe", "session", "list-trash"],
            &["aoe", "profile", "list"],
            &["aoe", "group", "list"],
            &["aoe", "project", "list", "--scope", "global"],
        ];
        for argv in cases {
            let cli = crate::cli::Cli::try_parse_from(*argv).unwrap();
            let command = super::super::classify(cli.command.as_ref()).unwrap();
            let output = evaluate(&command, &value, &source(), None).unwrap().stdout;
            assert!(
                output.chars().all(|ch| !ch.is_control() || ch == '\n'),
                "{argv:?}: {output:?}"
            );
            assert!(!output.contains("\nforged"), "{argv:?}: {output:?}");
            assert!(output.contains("café"), "{argv:?}: {output:?}");
        }
        for argv in [
            &["aoe", "session", "show", "parent", "--json"][..],
            &["aoe", "list", "--json"][..],
        ] {
            let cli = crate::cli::Cli::try_parse_from(argv).unwrap();
            let command = super::super::classify(cli.command.as_ref()).unwrap();
            let output = evaluate(&command, &value, &source(), None).unwrap().stdout;
            let json: serde_json::Value = serde_json::from_str(&output).unwrap();
            let row = if json.is_array() { &json[0] } else { &json };
            assert_eq!(row["title"], text);
            assert_eq!(row["command"], text);
            assert_eq!(row["path"], format!("/{text}"));
        }
        let missing = format!("missing-{text}");
        for identifier in ["par", missing.as_str()] {
            let args = ShowArgs {
                identifier: Some(identifier.into()),
                json: false,
            };
            let error = evaluate(&ScopedCommand::Show(&args), &value, &source(), None)
                .expect_err("ambiguous or absent identifiers must refuse");
            let outcome = super::super::ReadOutcome::from(error);
            let message = outcome.stderr.unwrap();
            assert!(
                message.chars().all(|ch| !ch.is_control() || ch == '\n'),
                "{message:?}"
            );
            assert!(!message.contains("\nforged"), "{message:?}");
        }
    }

    /// A degraded profile is the profile's own answer, not the snapshot's. A
    /// command that never reads that profile, the global project list, is
    /// still answerable, and the command that does read it says degraded.
    #[test]
    fn a_degraded_profile_does_not_refuse_a_profile_independent_read() {
        let mut value = snapshot(vec![session("a", WireStatus::Idle)]);
        let mut broken_health = health();
        broken_health.profile_enumeration = ComponentHealth::Degraded {
            code: HealthCode::ProfileEnumeration,
        };
        let broken = ProfileRead {
            name: "broken".into(),
            listed: true,
            aliases: vec![],
            groups: vec![],
            projects: vec![],
            health: broken_health,
        };
        value.profiles.push(broken);
        value.health.profiles.insert("broken".into(), broken_health);
        value.global_projects = vec![ProjectRead {
            name: "shared".into(),
            path: "/srv/shared".into(),
            merge_key: "/srv/shared".into(),
            scope: ProjectScope::Global,
            default_base_branch: None,
            default_tool: None,
            registered: true,
        }];

        let global = ProjectListArgs {
            json: false,
            scope: crate::cli::project::ScopeFilter::Global,
        };
        let output = render_projects(&global, &value, &source()).expect("a global list answers");
        assert!(output.contains("shared"), "{output}");

        let mut broken_source = source();
        broken_source.explicit_profile = Some("broken".into());
        let args = crate::cli::list::ListArgs {
            json: false,
            all: false,
            state: crate::cli::list::StateFilter::All,
        };
        let failure = render_list(&args, &value, &broken_source, false)
            .expect_err("the bad profile reports its own degradation");
        assert_eq!(failure.code(), "health_degraded");
    }

    /// An ambiguous id prefix is the one ambiguity the local path refuses, and
    /// it stays refused here, with the candidates. `cli::resolve_session`
    /// lists them and says how to resolve the pair, and that list is the only
    /// thing an operator can act on, so a refusal that dropped it would leave
    /// them with a code and nothing to do. The order is the local path's, and
    /// the snapshot hands them over unsorted on purpose.
    #[test]
    fn an_ambiguous_id_prefix_is_refused_with_the_candidates() {
        let mut first = session("a1", WireStatus::Idle);
        first.title = "First".into();
        let mut second = session("a2", WireStatus::Idle);
        second.title = "Second".into();
        let value = snapshot(vec![second, first]);
        let args = ShowArgs {
            identifier: Some("a".into()),
            json: false,
        };
        let failure =
            render_show(&args, &value, &source()).expect_err("an ambiguous prefix is refused");
        let outcome = super::super::ReadOutcome::from(failure);
        assert_eq!(outcome.exit, 1, "the local path exits 1 for this refusal");
        assert_eq!(
            outcome.stderr.as_deref(),
            Some(
                "Error: Ambiguous session identifier \"a\" matches 2 sessions:\n  \
                 a1 (First)\n  a2 (Second)\nUse a longer prefix or the full ID.\n"
            ),
            "the refusal must carry the local path's own candidates, in its order"
        );
    }

    #[test]
    fn alias_selection_preserves_display_and_excludes_unlisted_profiles_from_aggregate_reads() {
        let mut value = snapshot(vec![session("canonical", WireStatus::Idle)]);
        value.profiles[0].aliases = vec!["inside".into()];
        value.profiles.push(ProfileRead {
            name: "external".into(),
            listed: false,
            aliases: vec!["external-other".into()],
            groups: vec![],
            projects: vec![],
            health: health(),
        });
        let mut external = session("outside", WireStatus::Idle);
        external.profile = "external".into();
        value.sessions.push(external);
        let mut selected = source();
        let args = ListArgs {
            json: true,
            all: false,
            state: StateFilter::All,
        };
        for mode in 0..3 {
            selected.explicit_profile = (mode == 0).then(|| "inside".into());
            selected.env_profile = (mode == 1).then(|| OsString::from("inside"));
            value.default_profile = Some("inside".into());
            value.resolved_default_profile = Some("inside".into());
            let output = render_list(&args, &value, &selected, false).unwrap().stdout;
            let rows: serde_json::Value = serde_json::from_str(&output).unwrap();
            assert_eq!(rows.as_array().unwrap().len(), 1);
            assert_eq!(rows[0]["id"], "canonical");
            assert_eq!(rows[0]["profile"], "inside");
        }
        let human = render_list(
            &ListArgs {
                json: false,
                ..args
            },
            &value,
            &selected,
            false,
        )
        .unwrap()
        .stdout;
        assert!(human.starts_with("Profile: inside\n"), "{human}");
        let all = render_list(
            &ListArgs {
                json: true,
                all: true,
                state: StateFilter::All,
            },
            &value,
            &selected,
            false,
        )
        .unwrap()
        .stdout;
        let rows: serde_json::Value = serde_json::from_str(&all).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["profile"], "main");
        assert_eq!(
            render_profiles(&value).unwrap(),
            "Profiles:\n    main\n\nTotal: 1 profiles\n"
        );
        selected.explicit_profile = Some("external-other".into());
        let output = render_show(
            &ShowArgs {
                identifier: Some("outside".into()),
                json: true,
            },
            &value,
            &selected,
        )
        .unwrap()
        .stdout;
        let shown: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(shown["id"], "outside");
        assert_eq!(shown["profile"], "external-other");
        value.profiles[1].health.profile_data = ComponentHealth::Degraded {
            code: HealthCode::ProfileEnumeration,
        };
        let error = render_list(&args, &value, &selected, false).unwrap_err();
        let outcome = crate::cli::runtime_read::ReadOutcome::from(error);
        assert!(outcome.stderr.unwrap().contains("external-other"));
        assert_eq!(
            render_list(&ListArgs { all: true, ..args }, &value, &selected, false)
                .unwrap()
                .stdout,
            all
        );
    }
}
