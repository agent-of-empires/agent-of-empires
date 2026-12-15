use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

use serde::Serialize;

use crate::cli::terminal_text;

use super::dto::{
    component_healthy, freshness_observed, profile_component_healthy, ProfileRead, ProjectRead,
    ProjectScope, SessionRead, SnapshotData, WireState,
};
use super::endpoint::{selected_profile_source, ProfileSource};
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
                    let _ = writeln!(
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
                let _ = writeln!(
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
            && crate::process::systemd::has_process(session.status.session_status()))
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
            .map(|session| session.status.session_status()),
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
                .filter(|session| session.status.session_status() == status)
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
        struct ShowJson {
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
            status: session.status.json_str(),
            state: session.state.as_str(),
            trashed_at: wire_instant(session.trashed_at.as_deref())?,
            archived_at: wire_instant(session.archived_at.as_deref())?,
            snoozed_until: wire_instant(session.active_snoozed_until.as_deref())?,
            pinned_at: wire_instant(session.pinned_at.as_deref())?,
            agent_session_id: session.agent_session_id.clone(),
            parent_session_id: session.parent_session_id.clone(),
            profile: profile_name.to_string(),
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
        session.status.as_str()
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
        let _ = writeln!(
            output,
            "  State:   {} ({})",
            session.state.as_str(),
            timestamp.to_rfc3339()
        );
    }
    output.push_str(&format!("  Profile: {}\n", terminal_text(profile_name)));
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
        let _ = writeln!(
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
                scope: project.scope.as_str(),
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
            project.scope.as_str(),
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

impl ProjectScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Profile => "profile",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::runtime_read::dto::{
        ComponentHealth, Cursor, ProfileHealth, SnapshotHealth, StatusFreshness, WireStatus,
    };
    use crate::cli::runtime_read::endpoint::ReadRequestSource;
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
        use crate::cli::list::{table_title, WorktreeJson};
        use crate::session::Instance;

        fn session_json(inst: &Instance, profile: &str, systemd_active: bool) -> SessionJson {
            let mut wire = SessionRead::from_instance(inst);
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

        fn nest_children<'a>(instances: &[&'a Instance]) -> Vec<(&'a Instance, usize)> {
            list::nest_order(
                instances,
                |inst| inst.id.as_str(),
                |inst| inst.parent_session_id.as_deref(),
            )
            .into_iter()
            .map(|(index, depth)| (instances[index], depth))
            .collect()
        }
        /// The CLI, runtime wire and REST rows share one derivation, so they agree
        /// on the instant of every shared timestamp and on the worktree facts.
        #[test]
        #[serial_test::serial]
        fn projections_agree_on_shared_facts() {
            use crate::cli::runtime_read::dto::SessionRead;
            use crate::session::{WorkspaceInfo, WorkspaceRepo, WorktreeInfo};

            let _app = crate::session::test_support::isolate_app_dir();
            let now = crate::time::Timestamp::now();
            let instant = |value: &str| crate::time::Timestamp::parse_rfc3339(value).unwrap();
            let cases: [(&str, fn(&mut Instance)); 5] = [
                ("live", |_| {}),
                ("archived", |i| {
                    i.archived_at = Some(crate::time::Timestamp::now())
                }),
                ("trashed", |i| i.trash()),
                ("snoozed", |i| {
                    i.snoozed_until =
                        Some(crate::time::Timestamp::now() + crate::time::Duration::minutes(5))
                }),
                ("expired snooze", |i| {
                    i.snoozed_until =
                        Some(crate::time::Timestamp::now() - crate::time::Duration::minutes(5))
                }),
            ];
            for (label, mutate) in cases {
                let mut inst = Instance::new("t", "/repo");
                inst.pinned_at = Some(now);
                inst.worktree_info = Some(WorktreeInfo {
                    branch: "feat".into(),
                    main_repo_path: "/main".into(),
                    managed_by_aoe: true,
                    created_at: now,
                    base_branch: Some("base".into()),
                });
                inst.workspace_info = Some(WorkspaceInfo {
                    branch: "feat".into(),
                    workspace_dir: "/ws".into(),
                    created_at: now,
                    cleanup_on_delete: true,
                    repos: vec![WorkspaceRepo {
                        name: "a".into(),
                        source_path: "/a".into(),
                        branch: "feat".into(),
                        worktree_path: "/ws/a".into(),
                        main_repo_path: "/a".into(),
                        managed_by_aoe: true,
                        branch_preexisting: false,
                        base_branch: None,
                        base_branch_override: None,
                        diff_base_generation: 0,
                    }],
                });
                inst.base_branch_override = Some("up".into());
                inst.diff_base_generation = 3;
                inst.workspace_info.as_mut().unwrap().repos[0].diff_base_generation = 2;
                mutate(&mut inst);

                let cli =
                    serde_json::to_value(session_json(&inst, &inst.source_profile, false)).unwrap();
                let wire = SessionRead::from_instance(&inst);
                let rest = crate::server::api::sessions::session_response_from_instance(&inst);

                assert_eq!(wire.state.as_str(), cli["state"], "{label}");
                assert_eq!(
                    (
                        wire.base_branch_override.as_deref(),
                        wire.diff_base_generation,
                        wire.workspace_repos[0].diff_base_generation
                    ),
                    (
                        rest.base_branch_override.as_deref(),
                        rest.diff_base_generation,
                        rest.workspace_repos[0].diff_base_generation
                    ),
                    "{label}"
                );
                let shown = render_show(
                    &ShowArgs {
                        identifier: Some(inst.id.clone()),
                        json: true,
                    },
                    &snapshot(vec![SessionRead {
                        profile: "main".into(),
                        ..wire.clone()
                    }]),
                    &source(),
                )
                .unwrap();
                let shown: serde_json::Value = serde_json::from_str(&shown.stdout).unwrap();
                assert_eq!(shown["base_branch_override"], "up", "{label}");
                assert_eq!(shown["diff_base_generation"], 3, "{label}");
                assert_eq!(
                    shown["workspace_repos"],
                    serde_json::json!([{"name": "a", "diff_base_generation": 2}]),
                    "{label}"
                );
                let cli_time = |key: &str| cli[key].as_str().map(instant);
                let wire_time = |v: &Option<String>| v.as_deref().map(instant);
                let rest_time = |v: &Option<String>| v.as_deref().map(instant);
                assert_eq!(
                    cli_time("snoozed_until"),
                    wire_time(&wire.active_snoozed_until),
                    "{label}"
                );
                assert_eq!(
                    cli_time("snoozed_until"),
                    rest_time(&rest.snoozed_until),
                    "{label}"
                );
                assert_eq!(
                    cli_time("archived_at"),
                    wire_time(&wire.archived_at),
                    "{label}"
                );
                assert_eq!(
                    cli_time("archived_at"),
                    rest_time(&rest.archived_at),
                    "{label}"
                );
                assert_eq!(
                    cli_time("trashed_at"),
                    wire_time(&wire.trashed_at),
                    "{label}"
                );
                assert_eq!(
                    cli_time("trashed_at"),
                    rest_time(&rest.trashed_at),
                    "{label}"
                );
                assert_eq!(cli_time("pinned_at"), wire_time(&wire.pinned_at), "{label}");
                assert_eq!(cli_time("pinned_at"), rest_time(&rest.pinned_at), "{label}");
                assert_eq!(cli["worktree"]["branch"], "feat", "{label}");
                assert_eq!(wire.worktree.as_ref().unwrap().branch, "feat", "{label}");
                assert_eq!(rest.branch.as_deref(), Some("feat"), "{label}");
                assert_eq!(rest.base_branch.as_deref(), Some("base"), "{label}");
                assert!(
                    wire.has_managed_worktree && rest.has_managed_worktree,
                    "{label}"
                );
                assert_eq!(cli["workspace_repos"][0]["name"], "a", "{label}");
                assert_eq!(wire.workspace_repos[0].name, "a", "{label}");
                assert_eq!(rest.workspace_repos[0].name, "a", "{label}");
            }
        }

        /// An optional field the row has no value for is left out, as every other
        /// optional field in the struct is. A `null` here would make a consumer
        /// carry a branch that does not exist.
        #[test]
        fn a_worktree_without_a_base_branch_emits_no_key() {
            let row = |base_branch| WorktreeJson {
                branch: "feature".into(),
                main_repo_path: "/repo".into(),
                managed_by_aoe: true,
                base_branch,
            };
            let keys = |value: Option<String>| {
                let text = serde_json::to_string(&row(value)).expect("encodes");
                serde_json::from_str::<serde_json::Value>(&text).expect("is JSON")
            };
            assert!(
                keys(None).get("base_branch").is_none(),
                "an absent base branch is omitted, not null"
            );
            assert_eq!(
                keys(Some("main".into()))["base_branch"],
                serde_json::json!("main")
            );
        }
        /// #3472: `aoe add -P` children render under their parent in the table.
        #[test]
        fn nest_children_lists_each_child_under_its_listed_parent() {
            let row = |title: &str, parent: Option<&str>| {
                let mut inst = Instance::new(title, "/repo");
                inst.parent_session_id = parent.map(str::to_string);
                inst
            };
            let root = row("root", None);
            let child = row("child", Some(&root.id));
            let grandchild = row("grandchild", Some(&child.id));
            let orphan = row("orphan", Some("not-listed"));
            let other = row("other", None);
            let mut loop_a = row("loop-a", None);
            let loop_b = row("loop-b", Some(&loop_a.id));
            loop_a.parent_session_id = Some(loop_b.id.clone());

            let listed = [
                &grandchild,
                &root,
                &orphan,
                &child,
                &other,
                &loop_a,
                &loop_b,
            ];
            let titles: Vec<String> = nest_children(&listed)
                .into_iter()
                .map(|(inst, depth)| table_title(&inst.title, depth))
                .collect();
            assert_eq!(
                titles,
                [
                    "root",
                    "└ child",
                    "  └ grandchild",
                    "orphan",
                    "other",
                    "loop-a",
                    "└ loop-b",
                ]
            );

            assert_eq!(
                session_json(&child, "p", false)
                    .parent_session_id
                    .as_deref(),
                Some(root.id.as_str())
            );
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
        #[test]
        fn session_json_mirrors_the_api_snooze_and_pin_keys() {
            let now = crate::time::Timestamp::now();
            let future = now + crate::time::Duration::minutes(15);
            let past = now - crate::time::Duration::minutes(15);
            let row = |f: &dyn Fn(&mut Instance)| {
                let mut inst = Instance::new("z", "/repo");
                f(&mut inst);
                inst
            };
            let check = |label: &str, f: &dyn Fn(&mut Instance), snooze: bool, pin: bool, state| {
                let value = serde_json::to_value(session_json(&row(f), "p", false)).unwrap();
                let seen = (
                    value.get("snoozed_until").is_some(),
                    value.get("pinned_at").is_some(),
                    value["state"].as_str(),
                );
                assert_eq!(seen, (snooze, pin, Some(state)), "{label}: {value}");
            };

            check("plain row", &|_| {}, false, false, "live");
            check(
                "active snooze",
                &|i| i.snoozed_until = Some(future),
                true,
                false,
                "live",
            );
            check(
                "expired snooze",
                &|i| i.snoozed_until = Some(past),
                false,
                false,
                "live",
            );
            check("pinned", &|i| i.pinned_at = Some(now), false, true, "live");
            check(
                "snoozed and archived",
                &|i| {
                    i.archived_at = Some(now);
                    i.snoozed_until = Some(future);
                },
                true,
                false,
                "archived",
            );
            check(
                "pinned and snoozed",
                &|i| {
                    i.pinned_at = Some(now);
                    i.snoozed_until = Some(future);
                },
                true,
                true,
                "live",
            );
            check(
                "trashed and snoozed",
                &|i| {
                    i.snooze(30);
                    i.trash();
                },
                true,
                false,
                "trashed",
            );
            check(
                "trashed and pinned",
                &|i| {
                    i.pin();
                    i.trash();
                },
                false,
                true,
                "trashed",
            );
            check(
                "pinned and archived",
                &|i| {
                    i.archived_at = Some(now);
                    i.pinned_at = Some(now);
                },
                false,
                true,
                "archived",
            );

            let active = serde_json::to_value(session_json(
                &row(&|i| i.snoozed_until = Some(future)),
                "p",
                false,
            ))
            .unwrap();
            assert_eq!(
                active["snoozed_until"],
                serde_json::to_value(future).unwrap()
            );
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
        value.profiles[0].groups.push(super::super::dto::GroupRead {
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

    /// The id of the row a projection actually showed.
    ///
    /// A human projection names a title, a group and a status, and any of them
    /// can contain the letter a test is looking for, so an assertion on the
    /// printed text passes whether the first or the last match was picked. The
    /// id is the only part of a row that identifies it.
    fn shown_id(stdout: &str) -> String {
        serde_json::from_str::<serde_json::Value>(stdout)
            .expect("a json projection is json")
            .get("id")
            .and_then(serde_json::Value::as_str)
            .expect("a session projection carries an id")
            .to_string()
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial]
    fn list_json_uses_systemd_only_for_local_peers() {
        let _app = crate::session::test_support::isolate_app_dir();
        let manager = tempfile::tempdir().unwrap();
        std::fs::create_dir(manager.path().join("systemd")).unwrap();
        std::fs::write(manager.path().join("systemd/private"), "").unwrap();
        let _env = crate::session::test_support::EnvGuard::unset(&["DBUS_SESSION_BUS_ADDRESS"])
            .and_set("XDG_RUNTIME_DIR", manager.path());
        let cases = [
            (WireStatus::Running, WireState::Live, true),
            (WireStatus::Stopped, WireState::Live, false),
            (WireStatus::Creating, WireState::Live, false),
            (WireStatus::Deleting, WireState::Live, false),
            (WireStatus::Error, WireState::Live, false),
            (WireStatus::Idle, WireState::Archived, false),
            (WireStatus::Idle, WireState::Trashed, false),
        ];
        let rows = cases
            .iter()
            .enumerate()
            .map(|(index, (status, state, _))| {
                let mut row = session(&format!("row{index}"), *status);
                row.state = *state;
                row
            })
            .collect();
        let value = snapshot(rows);
        for enabled in [false, true] {
            crate::session::config::update_config(|config| config.systemd.enabled = enabled)
                .unwrap();
            for all in [false, true] {
                for local in [false, true] {
                    let args = ListArgs {
                        json: true,
                        all,
                        state: StateFilter::All,
                    };
                    let projection = evaluate(
                        &ScopedCommand::List(&args),
                        &value,
                        &source(),
                        local.then_some(Path::new("/owned-home")),
                    )
                    .unwrap();
                    let rendered: serde_json::Value =
                        serde_json::from_str(&projection.stdout).unwrap();
                    for (index, (_, _, eligible)) in cases.iter().enumerate() {
                        assert_eq!(
                            rendered[index]
                                .get("systemd_unit")
                                .and_then(serde_json::Value::as_str),
                            (enabled && local && *eligible)
                                .then(|| format!("aoe-session-row{index}-*.scope"))
                                .as_deref(),
                            "all={all}, local={local}, row={index}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn status_flags_preserve_json_then_quiet_then_verbose_precedence() {
        use clap::Parser;
        let value = snapshot(vec![
            session("a", WireStatus::Waiting),
            session("b", WireStatus::Creating),
        ]);
        let cases: [(&[&str], bool); 3] = [
            (&["aoe", "status", "--json", "-q", "-v"], true),
            (&["aoe", "status", "-q", "-v"], false),
            (&["aoe", "status", "--json", "-v"], true),
        ];
        let expected = serde_json::json!({
            "waiting": 1, "running": 0, "idle": 0, "stopped": 0, "error": 0, "total": 2
        });
        for (argv, json) in cases {
            let cli = crate::cli::Cli::try_parse_from(argv).unwrap();
            let command = super::super::classify(cli.command.as_ref()).unwrap();
            let output = evaluate(&command, &value, &source(), None).unwrap().stdout;
            if json {
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&output).unwrap(),
                    expected
                );
            } else {
                assert_eq!(output.trim().parse::<usize>().unwrap(), 1);
            }
        }
    }
    /// The human `Status:` line and the machine JSON disagree on purpose: one
    /// is read by a person, the other by a script that has always seen the
    /// lowercase spelling.
    #[test]
    fn show_json_spells_status_lowercase_while_the_human_line_keeps_the_wire_form() {
        let value = snapshot(vec![session("a", WireStatus::Waiting)]);
        let json = render_show(
            &ShowArgs {
                identifier: Some("a".into()),
                json: true,
            },
            &value,
            &source(),
        )
        .unwrap()
        .stdout;
        assert!(json.contains("\"status\": \"waiting\""), "{json}");

        let human = render_show(
            &ShowArgs {
                identifier: Some("a".into()),
                json: false,
            },
            &value,
            &source(),
        )
        .unwrap()
        .stdout;
        assert!(human.contains("  Status:  Waiting\n"), "{human}");
    }

    #[test]
    fn show_json_says_whether_the_title_is_still_the_generated_one() {
        for (title, generated) in [("Gurjaras", true), ("deploy fix", false)] {
            let json = render_show(
                &ShowArgs {
                    identifier: Some(title.into()),
                    json: true,
                },
                &snapshot(vec![session(title, WireStatus::Idle)]),
                &source(),
            )
            .unwrap()
            .stdout;
            let shown: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(shown["default_name"], generated, "{title}");
        }
    }

    #[test]
    #[serial_test::parallel]
    fn show_requires_an_identifier_without_tmux_context() {
        let _env = crate::session::test_support::EnvGuard::unset(&["TMUX_PANE"]);
        let value = snapshot(vec![session("a", WireStatus::Waiting)]);
        let error = render_show(
            &ShowArgs {
                identifier: None,
                json: false,
            },
            &value,
            &source(),
        )
        .unwrap_err();
        let outcome = crate::cli::runtime_read::ReadOutcome::from(error);
        assert_eq!(outcome.stdout, None);
        assert_eq!(outcome.exit, 1);
    }

    /// The per-profile listing closes on its own count, the way it always did,
    /// and only the human listing is the kind of output a notice follows.
    #[test]
    fn the_human_listing_closes_on_its_count_and_asks_for_a_notice() {
        let value = snapshot(vec![
            session("a", WireStatus::Waiting),
            session("b", WireStatus::Idle),
        ]);
        let args = crate::cli::list::ListArgs {
            json: false,
            all: false,
            state: StateFilter::All,
        };
        let projection = render_list(&args, &value, &source(), false).unwrap();
        assert!(projection.session_table);
        assert!(
            projection.stdout.ends_with("\nTotal: 2 sessions\n"),
            "{}",
            projection.stdout
        );

        let empty = snapshot(vec![]);
        let empty_projection = render_list(&args, &empty, &source(), false).unwrap();
        assert!(!empty_projection.session_table);
    }
    #[test]
    fn home_collapse_matches_only_exact_path_boundary() {
        let home = Path::new("/home/alice");
        assert_eq!(collapse_home("/home/alice", Some(home)), "~");
        assert_eq!(collapse_home("/home/alice/repo", Some(home)), "~/repo");
        assert_eq!(
            collapse_home("/home/alice2/repo", Some(home)),
            "/home/alice2/repo"
        );
        assert_eq!(collapse_home("/remote/home", None), "/remote/home");
    }

    /// A degraded profile is the profile's own answer, not the snapshot's. A
    /// command that never reads that profile, the global project list, is
    /// still answerable, and the command that does read it says degraded.
    #[test]
    fn a_degraded_profile_does_not_refuse_a_profile_independent_read() {
        let mut value = snapshot(vec![session("a", WireStatus::Idle)]);
        let mut broken_health = health();
        broken_health.profile_enumeration = ComponentHealth::Degraded {
            code: crate::cli::runtime_read::dto::HealthCode::ProfileEnumeration,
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

    #[test]
    fn projections_require_only_the_registries_they_read() {
        use crate::cli::runtime_read::dto::HealthCode;
        let mut value = snapshot(vec![session("known", WireStatus::Idle)]);
        value.health.global_metadata = ComponentHealth::Degraded {
            code: HealthCode::Metadata,
        };
        value.profiles[0].health.metadata = ComponentHealth::Degraded {
            code: HealthCode::Metadata,
        };
        let mut args = crate::cli::list::ListArgs {
            json: true,
            all: true,
            state: crate::cli::list::StateFilter::All,
        };
        for all in [true, false] {
            args.all = all;
            let output = render_list(&args, &value, &source(), false)
                .expect("projects do not affect sessions")
                .stdout;
            let rows: serde_json::Value = serde_json::from_str(&output).unwrap();
            assert_eq!(rows[0]["id"], "known");
        }
        value.profiles[0].health = ProfileHealth {
            profile_enumeration: ComponentHealth::Degraded {
                code: HealthCode::ProfileEnumeration,
            },
            profile_data: ComponentHealth::Degraded {
                code: HealthCode::ProfileEnumeration,
            },
            metadata: ComponentHealth::Healthy,
        };
        value.profiles[0].projects.push(ProjectRead {
            name: "registered".into(),
            path: "/repo".into(),
            merge_key: "/repo".into(),
            scope: ProjectScope::Profile,
            default_base_branch: None,
            default_tool: None,
            registered: true,
        });
        let args = ProjectListArgs {
            json: true,
            scope: ScopeFilter::Profile,
        };
        let output = render_projects(&args, &value, &source())
            .expect("groups and sessions do not affect projects");
        let rows: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(rows[0]["name"], "registered");
        value.profiles[0].health.metadata = ComponentHealth::Degraded {
            code: HealthCode::Metadata,
        };
        assert_eq!(
            render_projects(&args, &value, &source())
                .unwrap_err()
                .code(),
            "health_degraded"
        );
        let args = ProjectListArgs {
            json: true,
            scope: ScopeFilter::All,
        };
        value.profiles[0].projects.clear();
        value.health.global_metadata = ComponentHealth::Healthy;
        value.global_projects.push(ProjectRead {
            name: "global-readable".into(),
            path: "/global".into(),
            merge_key: "/global".into(),
            scope: ProjectScope::Global,
            default_base_branch: None,
            default_tool: None,
            registered: true,
        });
        let output = render_projects(&args, &value, &source())
            .expect("a broken profile registry preserves global entries");
        let rows: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(rows[0]["name"], "global-readable");
        value.health.global_metadata = ComponentHealth::Degraded {
            code: HealthCode::Metadata,
        };
        value.global_projects.clear();
        assert_eq!(render_projects(&args, &value, &source()).unwrap(), "[]\n");
    }

    #[test]
    fn a_projects_default_tool_renders_in_text_and_json_only_when_set() {
        let mut with_tool = project(
            "with-tool",
            Path::new("/srv/with-tool"),
            ProjectScope::Global,
        );
        with_tool.default_tool = Some("claude".into());
        let without_tool = project("no-tool", Path::new("/srv/no-tool"), ProjectScope::Global);
        let mut value = snapshot(vec![]);
        value.global_projects = vec![with_tool, without_tool];
        let render = |json| {
            let args = ProjectListArgs {
                json,
                scope: ScopeFilter::Global,
            };
            render_projects(&args, &value, &source()).expect("a global list answers")
        };

        let text = render(false);
        let (with_block, without_block) = text
            .split_once("no-tool")
            .expect("both projects are listed in order");
        assert!(
            with_block.contains("\n      default tool: claude\n"),
            "{text}"
        );
        assert!(!without_block.contains("default tool"), "{text}");

        let rows: Vec<serde_json::Value> = serde_json::from_str(&render(true)).unwrap();
        assert_eq!(rows[0]["default_tool"], "claude");
        assert!(rows[1].get("default_tool").is_none(), "{:?}", rows[1]);
    }

    /// The local resolver takes the first title match and the first
    /// project-path match, so two sessions sharing either answer the same way
    /// here. Only an ambiguous id prefix is refused, on both sides.
    #[test]
    fn a_shared_title_resolves_to_the_first_match_as_the_local_path_does() {
        let mut first = session("a", WireStatus::Idle);
        first.title = "same".into();
        let mut second = session("b", WireStatus::Idle);
        second.title = "same".into();
        let value = snapshot(vec![first, second]);

        let args = ShowArgs {
            identifier: Some("same".into()),
            json: true,
        };
        let projection = render_show(&args, &value, &source()).expect("the first match answers");
        assert_eq!(
            shown_id(&projection.stdout),
            "a",
            "the first match answers, so the assertion has to name the row it picked"
        );
    }

    /// Two sessions in one project is the ordinary "several sessions per
    /// project" state, so naming the project picks the first of them, exactly
    /// as the local resolver does.
    #[test]
    fn a_shared_project_path_resolves_to_the_first_match() {
        let value = snapshot(vec![
            session("a", WireStatus::Idle),
            session("b", WireStatus::Idle),
        ]);
        let args = ShowArgs {
            identifier: Some("/repo".into()),
            json: true,
        };
        let projection = render_show(&args, &value, &source()).expect("the first match answers");
        assert_eq!(
            shown_id(&projection.stdout),
            "a",
            "the first match answers, so the assertion has to name the row it picked"
        );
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

    /// A parent that names no row is printed as the bare id, the way the local
    /// path prints it, so the two agree on a child whose parent was purged.
    #[test]
    fn a_parent_that_names_no_row_is_printed_as_the_bare_id() {
        let mut orphan = session("child", WireStatus::Idle);
        orphan.parent_session_id = Some("gone".into());
        let value = snapshot(vec![orphan]);
        let args = ShowArgs {
            identifier: Some("child".into()),
            json: false,
        };
        let projection = render_show(&args, &value, &source()).expect("an orphan is shown");
        assert!(
            projection.stdout.contains("Parent:  gone"),
            "{}",
            projection.stdout
        );
    }

    /// `aoe profile` is a picker, so a profile named `default` is listed last,
    /// in the local `list_profiles_for_display` order, while the wire keeps the
    /// plain alphabetical enumeration `aoe list --all` prints.
    #[test]
    fn the_profile_listing_uses_picker_order() {
        let mut value = snapshot(vec![]);
        value.profiles = vec![
            ProfileRead {
                name: "default".into(),
                listed: true,
                aliases: vec![],
                groups: vec![],
                projects: vec![],
                health: health(),
            },
            ProfileRead {
                name: "main".into(),
                listed: true,
                aliases: vec![],
                groups: vec![],
                projects: vec![],
                health: health(),
            },
            ProfileRead {
                name: "zeta".into(),
                listed: true,
                aliases: vec![],
                groups: vec![],
                projects: vec![],
                health: health(),
            },
        ];
        value.default_profile = Some("main".into());
        let output = render_profiles(&value).expect("the listing renders");
        let listed: Vec<String> = output
            .lines()
            .filter(|line| line.starts_with("  *") || line.starts_with("    "))
            .map(|line| {
                line.trim_start()
                    .trim_start_matches('*')
                    .split_whitespace()
                    .next()
                    .expect("a name")
                    .to_string()
            })
            .collect();
        assert_eq!(listed, vec!["main", "zeta", "default"]);
    }

    /// Canonical aliases merge once, with the profile row shadowing global rows.
    #[test]
    #[serial_test::parallel]
    fn two_spellings_of_one_directory_are_one_project_here_as_they_are_locally() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let dir = tempfile::tempdir().expect("a real directory");
        let plain = dir.path().join("repo");
        let link = dir.path().join("link");
        std::fs::create_dir_all(&plain).expect("the project directory");
        std::os::unix::fs::symlink(&plain, &link).expect("the second spelling");

        let mut value = snapshot(vec![]);
        value.global_projects = vec![
            project("global-plain", &plain, ProjectScope::Global),
            project("global-link", &link, ProjectScope::Global),
        ];
        let mut main = value.profiles[0].clone();
        main.projects = vec![project("profile-plain", &plain, ProjectScope::Profile)];
        value.profiles = vec![main];

        let output = render_projects(
            &ProjectListArgs {
                json: true,
                scope: ScopeFilter::All,
            },
            &value,
            &source(),
        )
        .expect("the merged listing renders");
        let rows: Vec<serde_json::Value> = serde_json::from_str(&output).expect("json rows");
        let names: Vec<&str> = rows.iter().filter_map(|row| row["name"].as_str()).collect();
        // `load_merged` keeps the first global row it sees, drops the second
        // spelling of it, and lets the profile row replace the survivor.
        assert_eq!(names, vec!["profile-plain"], "{output}");
        assert_eq!(rows[0]["scope"], "profile", "{output}");
    }

    #[test]
    #[cfg(debug_assertions)]
    #[serial_test::serial]
    fn a_served_project_list_does_not_resolve_a_path_on_the_readers_own_filesystem() {
        use crate::server::test_support::{record_exchange, RecordedOwner, RecordingPins};

        let mut _env = crate::server::test_support::RuntimeEnvGuard::read_lock();
        let dir = tempfile::tempdir().expect("a temp app dir");
        _env.bind(dir.path());
        crate::session::create_profile("main").expect("the recorded profile");
        let app = crate::session::get_app_dir().expect("app dir");
        std::fs::write(app.join("config.toml"), "default_profile = \"main\"\n")
            .expect("seed the default");
        let work = dir.path().join("work/repo");
        let dev = dir.path().join("dev/repo");
        std::fs::create_dir_all(&work).expect("the first project directory");
        std::fs::create_dir_all(&dev).expect("the second project directory");
        std::fs::write(
            app.join("projects.json"),
            serde_json::to_vec_pretty(&serde_json::json!([
                {"name": "work-repo", "path": work.to_string_lossy(), "scope": "global"},
                {"name": "dev-repo", "path": dev.to_string_lossy(), "scope": "global"},
            ]))
            .expect("global registry"),
        )
        .expect("seed the global registry");

        let pins = RecordingPins {
            runtime_epoch: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
            prebind_instance_id: "11111111-2222-3333-4444-555555555555".into(),
            runtime_instance_id: "66666666-7777-8888-9999-aaaaaaaaaaaa".into(),
            observed_at: crate::time::Timestamp::parse_rfc3339("2026-01-01T00:00:00Z")
                .expect("a pinned instant"),
        };
        let exchange = record_exchange(&[], RecordedOwner::Remote, &pins);
        let args = ProjectListArgs {
            json: true,
            scope: ScopeFilter::All,
        };
        let render = || {
            let snapshot = crate::cli::runtime_read::dto::parse_snapshot(&exchange.snapshot)
                .expect("the recorded frame decodes");
            crate::cli::runtime_read::dto::validate_snapshot(&snapshot)
                .expect("the recorded frame is projectable");
            render_projects(&args, &snapshot, &source()).expect("the merged listing renders")
        };

        let distinct = render();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&distinct).expect("json rows");
        assert_eq!(rows.len(), 2, "{distinct}");

        // The reader's own filesystem now makes the two paths one directory.
        std::fs::remove_dir_all(&dev).expect("drop the second directory");
        std::os::unix::fs::symlink(&work, &dev).expect("one path reaches the other");
        assert_eq!(
            render(),
            distinct,
            "a symlinked path is the reader's own business"
        );

        // And with neither directory present, a renderer that resolved a path
        // would have nothing left to resolve.
        std::fs::remove_dir_all(&work).expect("drop the first directory");
        assert_eq!(
            render(),
            distinct,
            "the answer is the frame's, not the disk's"
        );
    }

    /// A row as the producer builds it: the path as stored, and the key the
    /// store's own rule computes for it on the producer's filesystem.
    fn project(name: &str, path: &Path, scope: ProjectScope) -> ProjectRead {
        ProjectRead {
            name: name.into(),
            path: path.to_string_lossy().to_string(),
            merge_key: crate::session::projects::canonical_key(path.to_string_lossy()),
            scope,
            default_base_branch: None,
            default_tool: None,
            registered: true,
        }
    }
    fn recorded_store(profile: &str) -> SnapshotData {
        let mut rows = crate::session::Storage::open_unwatched(profile)
            .unwrap()
            .load()
            .unwrap();
        for row in &mut rows {
            row.source_profile = profile.into();
        }
        recorded_rows(&rows, crate::server::runtime_ws::RecordedOwner::Remote)
    }

    fn recorded_rows(
        rows: &[crate::session::Instance],
        owner: crate::server::runtime_ws::RecordedOwner,
    ) -> SnapshotData {
        use crate::server::runtime_ws::{record_exchange, RecordingPins};
        let expected_uid = match owner {
            crate::server::runtime_ws::RecordedOwner::Local { uid } => Some(uid),
            crate::server::runtime_ws::RecordedOwner::Remote => None,
        };
        let frames = record_exchange(
            rows,
            owner,
            &RecordingPins {
                runtime_epoch: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
                prebind_instance_id: "bbbbbbbb-cccc-dddd-eeee-ffffffffffff".into(),
                runtime_instance_id: "cccccccc-dddd-eeee-ffff-000000000000".into(),
                observed_at: crate::time::Timestamp::parse_rfc3339("2026-01-01T00:00:00Z").unwrap(),
            },
        );
        let hello = super::super::dto::parse_hello(&frames.hello).unwrap();
        let snapshot = super::super::dto::parse_snapshot(&frames.snapshot).unwrap();
        super::super::dto::validate_hello(&hello).unwrap();
        super::super::dto::validate_snapshot(&snapshot).unwrap();
        super::super::dto::validate_cross_message(&hello, &snapshot, expected_uid).unwrap();
        snapshot
    }

    #[test]
    #[serial_test::serial]
    fn a_storage_group_move_with_no_immediate_parent_is_read_without_synthesis() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("main").unwrap();
        storage
            .update(|rows, groups| {
                let mut tree = crate::session::GroupTree::new_with_groups(rows, groups);
                tree.create_group("work");
                tree.rename_group("work", "missing/deep");
                *groups = tree.get_all_groups();
                Ok(())
            })
            .unwrap();
        let stored = storage.load_groups_readonly().unwrap();
        assert_eq!(
            stored
                .iter()
                .map(|group| group.path.as_str())
                .collect::<Vec<_>>(),
            ["missing/deep"]
        );
        let value = recorded_store("main");
        assert_eq!(
            value.profiles[0]
                .groups
                .iter()
                .map(|group| group.path.as_str())
                .collect::<Vec<_>>(),
            ["missing/deep"]
        );
        use clap::Parser;
        let cli = crate::cli::definition::Cli::try_parse_from(["aoe", "group", "list", "--json"])
            .unwrap();
        let command = crate::cli::runtime_read::classify(cli.command.as_ref()).unwrap();
        let output = evaluate(&command, &value, &source(), None).unwrap().stdout;
        let json: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(json[0]["path"], "missing/deep");
        assert_eq!(json[0]["session_count"], 0);
        assert_eq!(storage.load_groups_readonly().unwrap(), stored);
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
            code: super::super::dto::HealthCode::ProfileEnumeration,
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

    #[test]
    fn raw_legacy_names_keep_picker_admission_and_local_refusals() {
        let mut value = snapshot(vec![session("legacy", WireStatus::Idle)]);
        value.profiles[0]
            .projects
            .push(project("repo", Path::new("/repo"), ProjectScope::Profile));
        let args = ListArgs {
            json: true,
            all: true,
            state: StateFilter::All,
        };
        for name in ["ALL", "legacy\\name"] {
            value.profiles[0].name = name.into();
            value.sessions[0].profile = name.into();
            value.default_profile = Some(name.into());
            value.resolved_default_profile = Some(name.into());
            value.profiles[0].health.profile_enumeration = ComponentHealth::Degraded {
                code: super::super::dto::HealthCode::ProfileEnumeration,
            };
            value.health.profiles = BTreeMap::from([(name.into(), value.profiles[0].health)]);
            super::super::dto::validate_snapshot(&value).unwrap();
            let listed = render_list(&args, &value, &source(), false).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&listed.stdout).unwrap(),
                serde_json::json!([])
            );
            assert!(render_profiles(&value).unwrap().contains(name));
            let mut selected = source();
            let expected = crate::session::validate_profile_name(name)
                .unwrap_err()
                .to_string();
            for default_present in [true, false] {
                selected.explicit_profile = None;
                selected.env_profile = None;
                value.default_profile = default_present.then(|| name.into());
                let outcome = crate::cli::runtime_read::ReadOutcome::from(
                    render_list(&ListArgs { all: false, ..args }, &value, &selected, false)
                        .unwrap_err(),
                );
                assert_eq!(outcome.stderr, Some(format!("Error: {expected}\n")));
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn copied_alias_stores_keep_scoped_titles_commands_projects_and_ancestors() {
        let _home = crate::session::test_support::isolate_app_dir();
        let main = crate::session::Storage::new_unwatched("main").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = crate::session::get_profile_dir_path("main")
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        std::os::unix::fs::symlink(outside.path(), root.join("outside")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("outside-other")).unwrap();
        let external = crate::session::Storage::open_reference("outside").unwrap();
        let mut rows = Vec::new();
        for (profile, storage, status, path) in [
            ("main", main, crate::session::Status::Waiting, "/canonical"),
            (
                "outside",
                external,
                crate::session::Status::Running,
                "/external",
            ),
        ] {
            storage
                .update(|stored, _| {
                    for (id, parent) in [
                        ("parent", None),
                        ("child", Some("parent")),
                        ("orphan", Some("hidden-only")),
                    ] {
                        let mut row =
                            crate::session::Instance::new(&format!("{profile}-{id}"), path);
                        row.id = id.into();
                        row.command = format!("printf '{profile}\n'");
                        row.status = status;
                        row.parent_session_id = parent.map(str::to_owned);
                        stored.push(row);
                    }
                    if profile == "outside" {
                        let mut row = crate::session::Instance::new("outside-hidden-only", path);
                        row.id = "hidden-only".into();
                        stored.push(row);
                    }
                    Ok(())
                })
                .unwrap();
            std::fs::write(
                root.join(profile).join("projects.json"),
                serde_json::to_vec(&serde_json::json!([
                    {"name": format!("{profile}-project"), "path": path}
                ]))
                .unwrap(),
            )
            .unwrap();
            let mut loaded = storage.load().unwrap();
            for row in &mut loaded {
                row.source_profile = profile.into();
            }
            rows.extend(loaded);
        }
        let value = recorded_rows(&rows, crate::server::runtime_ws::RecordedOwner::Remote);
        let args = ListArgs {
            json: true,
            all: false,
            state: StateFilter::All,
        };
        let mut selected = source();
        for (name, profile, path, status) in [
            ("main", "main", "/canonical", "waiting"),
            ("outside-other", "outside", "/external", "running"),
        ] {
            selected.explicit_profile = Some(name.into());
            let shown = render_show(
                &ShowArgs {
                    identifier: Some("child".into()),
                    json: true,
                },
                &value,
                &selected,
            )
            .unwrap()
            .stdout;
            let shown: serde_json::Value = serde_json::from_str(&shown).unwrap();
            assert_eq!(shown["title"], format!("{profile}-child"));
            assert_eq!(shown["command"], format!("printf '{profile}\n'"));
            assert_eq!(shown["path"], path);
            assert_eq!(shown["status"], status);
            assert_eq!(shown["parent_session_id"], "parent");
            assert_eq!(shown["profile"], name);
            let human = render_show(
                &ShowArgs {
                    identifier: Some("child".into()),
                    json: false,
                },
                &value,
                &selected,
            )
            .unwrap()
            .stdout;
            assert!(human.contains(&format!("Parent:  {profile}-parent (parent)")));
            let projects = render_projects(
                &ProjectListArgs {
                    json: true,
                    scope: ScopeFilter::Profile,
                },
                &value,
                &selected,
            )
            .unwrap();
            let projects: serde_json::Value = serde_json::from_str(&projects).unwrap();
            assert_eq!(projects[0]["name"], format!("{profile}-project"));
            assert_eq!(projects[0]["path"], path);
        }
        selected.explicit_profile = Some("main".into());
        let human = render_show(
            &ShowArgs {
                identifier: Some("orphan".into()),
                json: false,
            },
            &value,
            &selected,
        )
        .unwrap()
        .stdout;
        assert!(human.contains("Parent:  hidden-only\n"));
        assert!(!human.contains("outside-hidden-only"));
        let all = render_list(&ListArgs { all: true, ..args }, &value, &selected, false)
            .unwrap()
            .stdout;
        let all: serde_json::Value = serde_json::from_str(&all).unwrap();
        assert_eq!(all.as_array().unwrap().len(), 3);
        assert!(all
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["profile"] == "main"));
        assert_eq!(
            render_profiles(&value).unwrap(),
            "Profiles:\n  * main (default)\n\nTotal: 1 profiles\n"
        );
    }
}
