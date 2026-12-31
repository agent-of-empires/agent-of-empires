//! The one-shot Hello and Snapshot contract for runtime CLI reads.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::time::Duration;

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// Version of the one-shot runtime-read exchange, independent of the HTTP runtime API.
pub const PROTOCOL_VERSION: u16 = 7;
/// Client establishment and exchange budget; also bounds the server's upgraded connection.
pub const CONNECTION_BUDGET: Duration = Duration::from_secs(15);
/// Frame and message ceiling for the one-shot exchange.
pub const MESSAGE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HelloData {
    pub protocol_version: u16,
    pub runtime_epoch: String,
    pub prebind_instance_id: String,
    pub runtime_instance_id: String,
    pub namespace: String,
    pub owner: Owner,
    pub local_owner: bool,
    pub health: AggregateHealth,
    pub profiles: Vec<ProfileHello>,
    pub status_freshness: StatusFreshness,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotData {
    pub namespace: String,
    pub cursor: Cursor,
    pub health: SnapshotHealth,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub default_profile: Option<String>,
    /// What the daemon resolved as the default, published whether or not the
    /// snapshot carries it. `default_profile` says whether that name resolves;
    /// this says which name, so a client that has to refuse can name the
    /// profile the user has to create.
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub resolved_default_profile: Option<String>,
    pub profiles: Vec<ProfileRead>,
    pub sessions: Vec<SessionRead>,
    pub global_projects: Vec<ProjectRead>,
    pub status_freshness: StatusFreshness,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub epoch: String,
    pub revision: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    pub kind: OwnerKind,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub uid: Option<u32>,
}

impl Owner {
    pub fn remote() -> Self {
        Self {
            kind: OwnerKind::Remote,
            uid: None,
        }
    }

    pub fn local(uid: u32) -> Self {
        Self {
            kind: OwnerKind::LocalOwner,
            uid: Some(uid),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OwnerKind {
    LocalOwner,
    Remote,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AggregateHealth {
    Healthy,
    Degraded { code: HealthCode },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotHealth {
    pub global_enumeration: ComponentHealth,
    pub global_metadata: ComponentHealth,
    #[serde(deserialize_with = "deserialize_profile_health_map")]
    pub profiles: BTreeMap<String, ProfileHealth>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ComponentHealth {
    Healthy,
    Degraded { code: HealthCode },
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthCode {
    Enumeration,
    ProfileEnumeration,
    Metadata,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileHealth {
    pub profile_enumeration: ComponentHealth,
    pub metadata: ComponentHealth,
    pub profile_data: ComponentHealth,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StatusFreshness {
    Unobserved {
        revision: u64,
        #[serde(deserialize_with = "deserialize_required_nullable")]
        observed_at: Option<String>,
    },
    Observed {
        revision: u64,
        observed_at: String,
    },
    Unavailable {
        #[serde(deserialize_with = "deserialize_required_nullable")]
        revision: Option<u64>,
        #[serde(deserialize_with = "deserialize_required_nullable")]
        observed_at: Option<String>,
    },
}

/// What the Hello says about one profile: its name, and whether the daemon
/// could read it at all. The inventory is not repeated, because the Snapshot
/// that follows carries every group and project of every profile and each of
/// them is validated there.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileHello {
    pub name: String,
    pub listed: bool,
    pub aliases: Vec<String>,
    pub health: ProfileHealth,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileRead {
    pub name: String,
    pub listed: bool,
    pub aliases: Vec<String>,
    pub groups: Vec<GroupRead>,
    pub projects: Vec<ProjectRead>,
    pub health: ProfileHealth,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupRead {
    pub name: String,
    pub path: String,
    pub children: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRead {
    pub name: String,
    pub path: String,
    /// Required daemon-computed equality key, never rendered or resolved on the client.
    pub merge_key: String,
    pub scope: ProjectScope,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub default_base_branch: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub default_tool: Option<String>,
    /// Registry membership is required; synthesized rows need a scoped session reference.
    pub registered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectScope {
    Global,
    Profile,
}

/// Session row in a runtime-read Snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRead {
    pub id: String,
    pub title: String,
    pub project_path: String,
    pub group_path: String,
    pub tool: String,
    pub command: String,
    pub profile: String,
    pub status: WireStatus,
    pub state: WireState,
    pub created_at: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub last_accessed_at: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub idle_entered_at: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_evidence: Option<crate::OperationErrorEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<crate::SessionRecovery>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub archived_at: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub ignored_at: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub trashed_at: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub active_snoozed_until: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub pinned_at: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub agent_session_id: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub parent_session_id: Option<String>,
    pub has_worktree_info: bool,
    pub has_managed_worktree: bool,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub worktree: Option<WorktreeRead>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub base_branch_override: Option<String>,
    pub diff_base_generation: u64,
    pub workspace_repos: Vec<WorkspaceRepo>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum WireStatus {
    Running,
    Waiting,
    Idle,
    Unknown,
    Stopped,
    Error,
    Starting,
    Deleting,
    Creating,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WireState {
    Live,
    Archived,
    Trashed,
}

impl WireState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Archived => "archived",
            Self::Trashed => "trashed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeRead {
    pub branch: String,
    pub main_repo_path: String,
    pub managed_by_aoe: bool,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub base_branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRepo {
    pub name: String,
    pub source_path: String,
    pub branch: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub base_branch_override: Option<String>,
    pub diff_base_generation: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ApplicationFrame {
    Hello(HelloData),
    Snapshot(SnapshotData),
}

pub fn parse_hello(bytes: &[u8]) -> Result<HelloData, FrameParseError> {
    if let Ok(probe) = serde_json::from_slice::<HelloVersionProbe>(bytes) {
        if probe.protocol_version != PROTOCOL_VERSION {
            return Err(FrameParseError::ProtocolVersion);
        }
    }
    match serde_json::from_slice::<ApplicationFrame>(bytes) {
        Ok(ApplicationFrame::Hello(data)) => Ok(data),
        Ok(ApplicationFrame::Snapshot(_)) => Err(FrameParseError::Schema),
        Err(_) => Err(FrameParseError::Schema),
    }
}

pub fn parse_snapshot(bytes: &[u8]) -> Result<SnapshotData, FrameParseError> {
    match serde_json::from_slice::<ApplicationFrame>(bytes) {
        Ok(ApplicationFrame::Snapshot(data)) => Ok(data),
        _ => Err(FrameParseError::Schema),
    }
}

#[derive(Debug)]
pub enum FrameParseError {
    ProtocolVersion,
    Schema,
}

struct HelloVersionProbe {
    protocol_version: u16,
}

impl<'de> Deserialize<'de> for HelloVersionProbe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ProbeVisitor;

        impl<'de> Visitor<'de> for ProbeVisitor {
            type Value = HelloVersionProbe;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a hello envelope")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut kind: Option<String> = None;
                let mut data: Option<serde_json::Value> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" if kind.replace(map.next_value()?).is_none() => {}
                        "data" if data.replace(map.next_value()?).is_none() => {}
                        _ => return Err(de::Error::duplicate_field("field")),
                    }
                }
                if kind.as_deref() != Some("hello") {
                    return Err(de::Error::custom("not a hello frame"));
                }
                let data = data.ok_or_else(|| de::Error::missing_field("data"))?;
                let mut object = match data {
                    serde_json::Value::Object(object) => object,
                    _ => return Err(de::Error::custom("hello data is not an object")),
                };
                let version = object
                    .remove("protocol_version")
                    .ok_or_else(|| de::Error::missing_field("protocol_version"))?;
                Ok(HelloVersionProbe {
                    protocol_version: serde_json::from_value(version)
                        .map_err(|_| de::Error::custom("invalid protocol version"))?,
                })
            }
        }

        deserializer.deserialize_map(ProbeVisitor)
    }
}

fn deserialize_required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

fn deserialize_profile_health_map<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, ProfileHealth>, D::Error>
where
    D: Deserializer<'de>,
{
    struct MapVisitor;

    impl<'de> Visitor<'de> for MapVisitor {
        type Value = BTreeMap<String, ProfileHealth>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map of profile health values")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut output = BTreeMap::new();
            while let Some(key) = map.next_key::<String>()? {
                let value = map.next_value()?;
                if output.insert(key.clone(), value).is_some() {
                    return Err(de::Error::custom(format!(
                        "duplicate profile health key {key:?}"
                    )));
                }
            }
            Ok(output)
        }
    }

    deserializer.deserialize_map(MapVisitor)
}

pub fn valid_namespace(value: &str) -> bool {
    let Some((kind, suffix)) = value.split_once(':') else {
        return false;
    };
    matches!(kind, "debug" | "release")
        && (1..=200).contains(&suffix.len())
        && suffix.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

pub fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

/// Shared by producer admission and validation of arbitrary peers.
pub fn invalid_session_profiles(sessions: &[SessionRead]) -> HashSet<&str> {
    let mut rejected = HashSet::new();
    let mut parents: HashMap<(&str, &str), Option<&str>> = HashMap::with_capacity(sessions.len());
    for session in sessions {
        if parents
            .insert(
                (session.profile.as_str(), session.id.as_str()),
                session.parent_session_id.as_deref(),
            )
            .is_some()
            || validate_session(session).is_err()
        {
            rejected.insert(session.profile.as_str());
        }
    }
    let mut seen = HashSet::new();
    for ((profile, id), parent) in &parents {
        if parent.is_none() || rejected.contains(profile) {
            continue;
        }
        seen.clear();
        let mut cursor = Some(*id);
        while let Some(node) = cursor {
            if !seen.insert(node) {
                rejected.insert(*profile);
                break;
            }
            cursor = parents.get(&(*profile, node)).copied().flatten();
        }
    }
    rejected
}

pub fn validate_cross_message(
    hello: &HelloData,
    snapshot: &SnapshotData,
    local_owner: Option<u32>,
) -> Result<(), &'static str> {
    if hello.runtime_epoch != snapshot.cursor.epoch {
        return Err("schema_invalid");
    }
    if hello.profiles.len() != snapshot.profiles.len()
        || hello
            .profiles
            .iter()
            .zip(&snapshot.profiles)
            .any(|(hello, snapshot)| {
                hello.name != snapshot.name
                    || hello.listed != snapshot.listed
                    || hello.aliases != snapshot.aliases
                    || hello.health != snapshot.health
            })
    {
        return Err("schema_invalid");
    }
    match local_owner {
        Some(uid) => {
            if hello.namespace != snapshot.namespace
                || !hello.local_owner
                || hello.owner.kind != OwnerKind::LocalOwner
                || hello.owner.uid != Some(uid)
            {
                return Err("peer_identity");
            }
        }
        None => {
            if hello.namespace != snapshot.namespace
                || hello.local_owner
                || hello.owner.kind != OwnerKind::Remote
                || hello.owner.uid.is_some()
            {
                return Err("schema_invalid");
            }
        }
    }
    Ok(())
}

/// Preserve registry order and validate group-tree references, not filesystem syntax.
pub fn validate_groups(groups: &[GroupRead]) -> Result<(), &'static str> {
    let mut unique: HashSet<&str> = HashSet::new();
    for group in groups {
        if !unique.insert(group.path.as_str()) {
            return Err("schema_invalid");
        }
    }
    let paths = unique;
    for group in groups {
        let expected_name = group.path.rsplit('/').next().unwrap_or_default();
        if group.name != expected_name {
            return Err("schema_invalid");
        }
        // Child lists may be incomplete, but every named child must exist.
        let mut child_names: HashSet<&str> = HashSet::new();
        for child in &group.children {
            let child_path = format!("{}/{}", group.path, child);
            if !child_names.insert(child.as_str()) || !paths.contains(child_path.as_str()) {
                return Err("schema_invalid");
            }
        }
    }
    Ok(())
}

/// Validate project scope, paths and exact registry identities.
pub fn validate_projects(
    projects: &[ProjectRead],
    scope: ProjectScope,
) -> Result<(), &'static str> {
    let mut identities = HashSet::new();
    for project in projects {
        if project.scope as u8 != scope as u8
            // The global list is the global registry, so every row in it is
            // registered by definition; only a profile list may hold a
            // synthesized row.
            || (matches!(scope, ProjectScope::Global) && !project.registered)
            || !(if project.registered {
                valid_stored_project_path(&project.path)
            } else {
                valid_session_project_path(&project.path)
            })
            || (project.merge_key.is_empty()
                && (project.registered || !project.path.is_empty()))
            || !identities.insert((
                project.name.as_str(),
                project.path.as_str(),
                project.registered,
            ))
        {
            return Err("schema_invalid");
        }
    }
    Ok(())
}

fn validate_session(session: &SessionRead) -> Result<(), &'static str> {
    // Stored display text is preserved; identifiers retain their own checks.
    validate_safe_text(&session.id)?;
    if session.profile.is_empty() {
        return Err("schema_invalid");
    }
    if session
        .agent_session_id
        .as_deref()
        .is_some_and(|value| !valid_text(value))
        || session
            .parent_session_id
            .as_deref()
            .is_some_and(|value| !valid_text(value))
    {
        return Err("schema_invalid");
    }
    if !valid_session_project_path(&session.project_path) {
        return Err("schema_invalid");
    }
    for value in [
        session.last_accessed_at.as_deref(),
        session.idle_entered_at.as_deref(),
        session.archived_at.as_deref(),
        session.trashed_at.as_deref(),
        session.active_snoozed_until.as_deref(),
        session.pinned_at.as_deref(),
        session.ignored_at.as_deref(),
    ] {
        if value.is_some_and(|value| !valid_timestamp(value)) {
            return Err("schema_invalid");
        }
    }
    if !valid_timestamp(&session.created_at) {
        return Err("schema_invalid");
    }
    match session.state {
        WireState::Live if session.archived_at.is_some() || session.trashed_at.is_some() => {
            return Err("schema_invalid")
        }
        WireState::Archived if session.archived_at.is_none() || session.trashed_at.is_some() => {
            return Err("schema_invalid")
        }
        WireState::Trashed if session.trashed_at.is_none() => return Err("schema_invalid"),
        _ => {}
    }
    if session.has_worktree_info != session.worktree.is_some() {
        return Err("schema_invalid");
    }
    if session.has_managed_worktree && session.worktree.is_none() {
        return Err("schema_invalid");
    }
    if let Some(worktree) = &session.worktree {
        if session.has_managed_worktree != worktree.managed_by_aoe
            || !valid_stored_project_path(&worktree.main_repo_path)
        {
            return Err("schema_invalid");
        }
    }
    // Preserve workspace order and native basenames; identity is (name, source_path).
    let mut repo_identities: HashSet<(&str, &str)> = HashSet::new();
    for repository in &session.workspace_repos {
        if !valid_absolute_path(&repository.source_path)
            || !repo_identities.insert((&repository.name, &repository.source_path))
        {
            return Err("schema_invalid");
        }
    }
    Ok(())
}

fn valid_text(value: &str) -> bool {
    !value.chars().any(is_c1_c0)
}

fn validate_safe_text(value: &str) -> Result<(), &'static str> {
    (!value.is_empty() && valid_text(value))
        .then_some(())
        .ok_or("schema_invalid")
}

fn is_c1_c0(value: char) -> bool {
    matches!(
        value as u32,
        0x00..=0x1f | 0x7f..=0x9f | 0x2028..=0x2029 | 0x202a..=0x202e | 0x2066..=0x2069
    )
}

/// Require the producer's UTC spelling: `YYYY-MM-DDTHH:MM:SS[.f{3,6,9}]Z`.
pub fn valid_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return false;
    }
    // The head is 19 bytes: a whole second puts its `Z` at index 19, and a
    // fractional part puts a `.` there before the final `Z`.
    let fraction: &[u8] = match bytes.len() {
        20 => &[],
        length if length > 21 => match bytes[19] {
            b'.' => &bytes[20..length - 1],
            _ => return false,
        },
        _ => return false,
    };
    if !matches!(fraction.len(), 0 | 3 | 6 | 9) || !fraction.iter().all(u8::is_ascii_digit) {
        return false;
    }
    value.ends_with('Z') && crate::time::Timestamp::parse_rfc3339(value).is_ok()
}

/// Canonical absolute POSIX spelling; native components may contain controls, but not NUL.
fn valid_absolute_path(value: &str) -> bool {
    value == "/"
        || (value.starts_with('/')
            && value.split('/').skip(1).all(|component| {
                !component.is_empty()
                    && component != "."
                    && component != ".."
                    && !component.contains('\0')
            }))
}

/// Stored absolute spellings are opaque and need not be lexically normalized.
pub fn valid_stored_project_path(value: &str) -> bool {
    value.starts_with('/') && !value.contains('\0')
}

/// The existing session writer uses an empty string for a non-UTF-8 native path.
pub fn valid_session_project_path(value: &str) -> bool {
    value.is_empty() || valid_stored_project_path(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hello_protocol_version_is_checked_before_dto_use() {
        let frame = json!({
            "kind": "hello",
            "data": {
                "protocol_version": 1,
                "runtime_epoch": "not-a-uuid"
            }
        });
        assert!(matches!(
            parse_hello(frame.to_string().as_bytes()),
            Err(FrameParseError::ProtocolVersion)
        ));
    }

    #[test]
    fn stored_custom_tools_and_git_labels_do_not_poison_a_session() {
        let mut session = session_with_repos(vec![WorkspaceRepo {
            base_branch_override: None,
            diff_base_generation: 0,
            name: "repo".into(),
            source_path: "/repo".into(),
            branch: "feature\u{202e}review".into(),
        }]);
        session.tool = "custom\tagent".into();
        session.has_worktree_info = true;
        session.has_managed_worktree = true;
        session.worktree = Some(WorktreeRead {
            branch: "feature\u{202e}review".into(),
            main_repo_path: "/repo/".into(),
            managed_by_aoe: true,
            base_branch: Some("base\u{2066}review".into()),
        });
        assert_eq!(validate_session(&session), Ok(()));
        session.has_managed_worktree = false;
        assert_eq!(validate_session(&session), Err("schema_invalid"));
    }

    fn session_with_repos(repos: Vec<WorkspaceRepo>) -> SessionRead {
        SessionRead {
            base_branch_override: None,
            diff_base_generation: 0,
            id: "a".into(),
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
            workspace_repos: repos,
        }
    }
}
