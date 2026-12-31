//! Consumer validation that uses the local profile-name grammar.

use std::collections::{HashMap, HashSet};

use aoe_daemon_client::runtime_read::{
    invalid_session_profiles, valid_namespace, valid_timestamp, valid_uuid, validate_groups,
    validate_projects, AggregateHealth, ComponentHealth, HealthCode, HelloData, OwnerKind,
    ProfileHealth, ProfileHello, ProfileRead, ProjectScope, SnapshotData, StatusFreshness,
    PROTOCOL_VERSION,
};

pub(crate) fn validate_hello(hello: &HelloData) -> Result<(), &'static str> {
    if hello.protocol_version != PROTOCOL_VERSION {
        return Err("protocol_mismatch");
    }
    if !valid_namespace(&hello.namespace)
        || !valid_uuid(&hello.runtime_epoch)
        || !valid_uuid(&hello.prebind_instance_id)
        || !valid_uuid(&hello.runtime_instance_id)
    {
        return Err("schema_invalid");
    }
    match (hello.local_owner, hello.owner.kind, hello.owner.uid) {
        (true, OwnerKind::LocalOwner, Some(_)) => {}
        (false, OwnerKind::Remote, None) => {}
        _ => return Err("schema_invalid"),
    }
    validate_profile_hellos(&hello.profiles)?;
    validate_freshness(&hello.status_freshness)?;
    if let AggregateHealth::Degraded { code } = hello.health {
        validate_health_code(code, &hello_health_codes())?;
    }
    Ok(())
}

pub(crate) fn validate_snapshot(snapshot: &SnapshotData) -> Result<(), &'static str> {
    if !valid_namespace(&snapshot.namespace)
        || !valid_uuid(&snapshot.cursor.epoch)
        || snapshot.cursor.revision == 0
    {
        return Err("schema_invalid");
    }
    validate_global_health(snapshot.health.global_enumeration)?;
    validate_global_health(snapshot.health.global_metadata)?;
    validate_profiles(&snapshot.profiles)?;
    if snapshot.health.profiles.len() != snapshot.profiles.len() {
        return Err("schema_invalid");
    }
    for profile in &snapshot.profiles {
        let health = snapshot
            .health
            .profiles
            .get(&profile.name)
            .ok_or("schema_invalid")?;
        // The map and profile row must describe the same load.
        if *health != profile.health {
            return Err("schema_invalid");
        }
        validate_profile_health(&profile.health)?;
    }
    // `default_profile` names a row this snapshot carries or names nothing.
    // The resolved name beside it may name no row, and that is not a schema
    // fault: it is the state a client reports by name.
    if let Some(default) = &snapshot.default_profile {
        if !snapshot
            .profiles
            .iter()
            .any(|profile| &profile.name == default || profile.aliases.contains(default))
        {
            return Err("schema_invalid");
        }
    }
    if let Some(resolved) = &snapshot.resolved_default_profile {
        if resolved.is_empty() {
            return Err("schema_invalid");
        }
    }

    validate_freshness(&snapshot.status_freshness)?;
    validate_projects(&snapshot.global_projects, ProjectScope::Global)?;
    let mut profile_groups: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut profile_projects: HashMap<&str, HashSet<&str>> = HashMap::new();
    // Every project path a session of that profile uses, so an unregistered
    // project row can be checked against the row that justifies it.
    let mut profile_session_paths: HashMap<&str, HashSet<&str>> = HashMap::new();
    for session in &snapshot.sessions {
        profile_session_paths
            .entry(session.profile.as_str())
            .or_default()
            .insert(session.project_path.as_str());
    }
    for profile in &snapshot.profiles {
        profile_groups.insert(
            profile.name.as_str(),
            profile
                .groups
                .iter()
                .map(|group| group.path.as_str())
                .collect(),
        );
        profile_projects.insert(
            profile.name.as_str(),
            profile
                .projects
                .iter()
                .map(|project| project.path.as_str())
                .collect(),
        );
        // An unregistered row exists only to make a session's project path
        // resolve, so a session row of this profile must name it. Without
        // that, a server could withhold a registry project by relabelling it.
        let used = profile_session_paths
            .get(profile.name.as_str())
            .cloned()
            .unwrap_or_default();
        if profile
            .projects
            .iter()
            .any(|project| !project.registered && !used.contains(project.path.as_str()))
        {
            return Err("schema_invalid");
        }
    }
    let global_projects: HashSet<&str> = snapshot
        .global_projects
        .iter()
        .map(|project| project.path.as_str())
        .collect();
    if !invalid_session_profiles(&snapshot.sessions).is_empty() {
        return Err("schema_invalid");
    }
    for session in &snapshot.sessions {
        let groups = profile_groups
            .get(session.profile.as_str())
            .ok_or("schema_invalid")?;
        let projects = profile_projects
            .get(session.profile.as_str())
            .ok_or("schema_invalid")?;
        if (!session.group_path.is_empty() && !groups.contains(session.group_path.as_str()))
            || (!projects.contains(session.project_path.as_str())
                && !global_projects.contains(session.project_path.as_str()))
        {
            return Err("schema_invalid");
        }
    }
    Ok(())
}

/// Profiles in the producer's own order, which is the order a local
/// `aoe profile` prints them in. The wire therefore carries presentation, and
/// the identity rule is uniqueness rather than a canonical sort.
fn validate_profiles(profiles: &[ProfileRead]) -> Result<(), &'static str> {
    let mut names = HashSet::new();
    let mut selectable: HashSet<&str> = profiles
        .iter()
        .map(|profile| profile.name.as_str())
        .collect();
    for profile in profiles {
        if !names.insert(profile.name.as_str()) {
            return Err("schema_invalid");
        }
        if profile.name.is_empty()
            || (!profile.listed && !crate::session::valid_profile_name(&profile.name))
        {
            return Err("schema_invalid");
        }
        validate_aliases(&profile.aliases, &mut selectable)?;
        validate_profile_health(&profile.health)?;
        validate_groups(&profile.groups)?;
        validate_projects(&profile.projects, ProjectScope::Profile)?;
    }
    Ok(())
}

/// Hello names and aliases are correlated with the complete snapshot.
fn validate_profile_hellos(profiles: &[ProfileHello]) -> Result<(), &'static str> {
    let mut names = HashSet::new();
    let mut selectable: HashSet<&str> = profiles
        .iter()
        .map(|profile| profile.name.as_str())
        .collect();
    for profile in profiles {
        if !names.insert(profile.name.as_str()) {
            return Err("schema_invalid");
        }
        if profile.name.is_empty()
            || (!profile.listed && !crate::session::valid_profile_name(&profile.name))
        {
            return Err("schema_invalid");
        }
        validate_aliases(&profile.aliases, &mut selectable)?;
        validate_profile_health(&profile.health)?;
    }
    Ok(())
}

fn validate_aliases<'a>(
    aliases: &'a [String],
    names: &mut HashSet<&'a str>,
) -> Result<(), &'static str> {
    for alias in aliases {
        if !crate::session::valid_profile_name(alias) || !names.insert(alias.as_str()) {
            return Err("schema_invalid");
        }
    }
    Ok(())
}

fn validate_profile_health(health: &ProfileHealth) -> Result<(), &'static str> {
    validate_profile_component(health.profile_enumeration)?;
    validate_profile_component(health.metadata)?;
    validate_profile_component(health.profile_data)
}

/// One health code against the components that may actually carry it. The
/// client's vocabulary is the producer's, and each component is degraded by
/// its own failure, so a code outside the component's own set is a schema
/// violation rather than a fact about the daemon.
fn validate_health_code(code: HealthCode, allowed: &[HealthCode]) -> Result<(), &'static str> {
    if allowed.contains(&code) {
        Ok(())
    } else {
        Err("schema_invalid")
    }
}

/// The codes a global component is degraded by.
const GLOBAL_HEALTH_CODES: &[HealthCode] = &[HealthCode::Enumeration, HealthCode::Metadata];

/// The codes a profile-scoped component is degraded by.
const PROFILE_COMPONENT_CODES: &[HealthCode] =
    &[HealthCode::ProfileEnumeration, HealthCode::Metadata];

/// The aggregate a Hello may carry: exactly the union of the codes the
/// components folded into it can each carry, so the roll-up cannot name a code
/// the components it rolls up are incapable of. Derived rather than written
/// out, because a hand-written subset of the union is a way to refuse a Hello
/// the producer is entitled to send.
fn hello_health_codes() -> Vec<HealthCode> {
    let mut codes: Vec<HealthCode> = Vec::new();
    for component in [GLOBAL_HEALTH_CODES, PROFILE_COMPONENT_CODES] {
        for code in component {
            if !codes.contains(code) {
                codes.push(*code);
            }
        }
    }
    codes
}

fn validate_global_health(health: ComponentHealth) -> Result<(), &'static str> {
    if let ComponentHealth::Degraded { code } = health {
        validate_health_code(code, GLOBAL_HEALTH_CODES)?;
    }
    Ok(())
}

fn validate_profile_component(health: ComponentHealth) -> Result<(), &'static str> {
    if let ComponentHealth::Degraded { code } = health {
        validate_health_code(code, PROFILE_COMPONENT_CODES)?;
    }
    Ok(())
}

fn validate_freshness(freshness: &StatusFreshness) -> Result<(), &'static str> {
    match freshness {
        StatusFreshness::Unobserved {
            revision,
            observed_at,
        } => (*revision == 0 && observed_at.is_none())
            .then_some(())
            .ok_or("schema_invalid"),
        StatusFreshness::Observed {
            revision,
            observed_at,
        } => (*revision != 0 && valid_timestamp(observed_at))
            .then_some(())
            .ok_or("schema_invalid"),
        StatusFreshness::Unavailable {
            revision,
            observed_at,
        } => (revision.is_none() && observed_at.is_none())
            .then_some(())
            .ok_or("schema_invalid"),
    }
}

pub(crate) fn freshness_observed(freshness: &StatusFreshness) -> bool {
    matches!(freshness, StatusFreshness::Observed { .. })
}

pub(crate) fn component_healthy(health: &ComponentHealth) -> bool {
    matches!(health, ComponentHealth::Healthy)
}

pub(crate) fn profile_component_healthy(health: &ComponentHealth) -> bool {
    component_healthy(health)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aoe_daemon_client::runtime_read::{
        validate_cross_message, Cursor, Owner, ProjectRead, SessionRead, SnapshotHealth, WireState,
        WireStatus,
    };
    use std::collections::BTreeMap;

    fn health() -> ProfileHealth {
        ProfileHealth {
            profile_enumeration: ComponentHealth::Healthy,
            metadata: ComponentHealth::Healthy,
            profile_data: ComponentHealth::Healthy,
        }
    }

    fn snapshot() -> SnapshotData {
        SnapshotData {
            namespace: "debug:agent-of-empires-dev".into(),
            cursor: Cursor {
                epoch: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
                revision: 1,
            },
            health: SnapshotHealth {
                global_enumeration: ComponentHealth::Healthy,
                global_metadata: ComponentHealth::Healthy,
                profiles: BTreeMap::new(),
            },
            default_profile: Some("main".into()),
            resolved_default_profile: Some("main".into()),
            profiles: vec![ProfileRead {
                name: "main".into(),
                listed: true,
                aliases: vec![],
                groups: vec![],
                projects: vec![],
                health: health(),
            }],
            sessions: vec![],
            global_projects: vec![],
            status_freshness: StatusFreshness::Observed {
                revision: 1,
                observed_at: "2026-01-01T00:00:00Z".into(),
            },
        }
    }

    /// A local Hello must agree with the admitted peer UID.
    fn local_hello(uid: Option<u32>) -> HelloData {
        HelloData {
            protocol_version: PROTOCOL_VERSION,
            runtime_epoch: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
            prebind_instance_id: "bbbbbbbb-cccc-dddd-eeee-ffffffffffff".into(),
            runtime_instance_id: "cccccccc-dddd-eeee-ffff-000000000000".into(),
            namespace: "debug:agent-of-empires-dev".into(),
            owner: Owner {
                kind: OwnerKind::LocalOwner,
                uid,
            },
            local_owner: true,
            health: AggregateHealth::Healthy,
            profiles: vec![ProfileHello {
                name: "main".into(),
                listed: true,
                aliases: vec![],
                health: health(),
            }],
            status_freshness: StatusFreshness::Observed {
                revision: 1,
                observed_at: "2026-01-01T00:00:00Z".into(),
            },
        }
    }

    #[test]
    fn a_local_owner_the_admitted_uid_does_not_match_is_a_peer_identity_refusal() {
        let value = snapshot();
        assert_eq!(
            validate_cross_message(&local_hello(Some(501)), &value, Some(501)),
            Ok(()),
            "the uid the client admitted is the uid the Hello claims"
        );
        assert_eq!(
            validate_cross_message(&local_hello(Some(501)), &value, Some(0)),
            Err("peer_identity"),
            "a publisher claiming a uid other than the admitted one is not the publisher"
        );
        assert_eq!(
            validate_cross_message(&local_hello(None), &value, Some(501)),
            Err("peer_identity"),
            "a local owner that names no uid cannot be the uid that was admitted"
        );
    }

    /// One parent chain of `len` rows, built flat so that constructing the
    /// input cannot itself recurse.
    fn parent_chain_snapshot(len: usize) -> SnapshotData {
        let mut value = snapshot();
        value.health.profiles.insert("main".into(), health());
        value.profiles[0].projects = vec![ProjectRead {
            name: "repo".into(),
            path: "/repo".into(),
            merge_key: "/repo".into(),
            scope: ProjectScope::Profile,
            default_base_branch: None,
            default_tool: None,
            registered: true,
        }];
        let base = SessionRead {
            base_branch_override: None,
            diff_base_generation: 0,
            id: "s0".into(),
            title: "A".into(),
            project_path: "/repo".into(),
            group_path: String::new(),
            tool: "tool".into(),
            command: String::new(),
            profile: "main".into(),
            status: WireStatus::Idle,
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
        };
        value.sessions = (0..len)
            .map(|index| {
                let mut row = base.clone();
                row.id = format!("s{index}");
                row.parent_session_id = (index > 0).then(|| format!("s{}", index - 1));
                row
            })
            .collect();
        value
    }

    #[test]
    fn profile_scoped_ids_preserve_independent_parent_graphs() {
        let mut value = parent_chain_snapshot(2);
        let mut hidden = value.profiles[0].clone();
        hidden.name = "outside".into();
        hidden.listed = false;
        value.profiles.push(hidden);
        value.health.profiles.insert("outside".into(), health());
        let copy: Vec<_> = value
            .sessions
            .iter()
            .cloned()
            .map(|mut row| {
                row.profile = "outside".into();
                row
            })
            .collect();
        value.sessions.extend(copy);
        assert_eq!(validate_snapshot(&value), Ok(()));
        let mut duplicate = value.clone();
        duplicate.sessions.push(duplicate.sessions[2].clone());
        assert_eq!(validate_snapshot(&duplicate), Err("schema_invalid"));
        let mut cycle = value.clone();
        cycle.sessions[2].parent_session_id = Some("s1".into());
        assert_eq!(validate_snapshot(&cycle), Err("schema_invalid"));
        let mut listed_copy = value.clone();
        listed_copy.profiles[1].listed = true;
        assert_eq!(validate_snapshot(&listed_copy), Ok(()));
        value.sessions[0].parent_session_id = Some("hidden-only".into());
        let mut hidden_only = value.sessions[2].clone();
        hidden_only.id = "hidden-only".into();
        value.sessions.push(hidden_only);
        assert_eq!(validate_snapshot(&value), Ok(()));
    }

    #[test]
    fn accepted_stored_titles_do_not_refuse_the_snapshot() {
        let mut value = parent_chain_snapshot(1);
        for title in [
            "",
            "line1\nline2",
            "left\u{0085}right",
            "\u{202e}title",
            "\u{1b}[31mred",
        ] {
            value.sessions[0].title = title.into();
            assert_eq!(validate_snapshot(&value), Ok(()), "{title:?}");
        }
        value.sessions[0].id = "invalid\nidentifier".into();
        assert_eq!(validate_snapshot(&value), Err("schema_invalid"));
    }

    #[test]
    fn a_deep_parent_chain_is_accepted() {
        assert_eq!(validate_snapshot(&parent_chain_snapshot(500)), Ok(()));
    }
}
