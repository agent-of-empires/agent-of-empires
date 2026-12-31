//! Host-owned policy for plugin-driven session automation (#2897):

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use rusqlite::Connection;

use aoe_plugin_api::acp::ApprovalClass;

use crate::acp::option_catalog::AgentOptionEntry;
use crate::acp::state::ConfigOptionCategory;
use crate::events;
use crate::plugin::host_api::DispatchError;
use crate::plugin::protocol::codes;

pub(crate) const MAX_PLUGIN_CREATES_PER_HOUR: u64 = 20;
pub const MAX_ACTIVE_PLUGIN_SESSIONS: usize = 5;
pub const MAX_PLUGIN_TURNS_PER_HOUR: u64 = 120;
/// Separate from turns: a plugin pings sessions it did not create, one message per event.
pub const MAX_PLUGIN_MESSAGES_PER_HOUR: u64 = 600;

const ROLLING_WINDOW_MS: i64 = 60 * 60 * 1000;
const LEDGER_RETENTION_PER_TOPIC: usize = 2000;

const TRUSTED_MODE_TABLE: &[(&str, ApprovalClass)] = &[
    ("default", ApprovalClass::Interactive),
    ("plan", ApprovalClass::Guarded),
    ("acceptEdits", ApprovalClass::Unattended),
    ("bypassPermissions", ApprovalClass::Unattended),
    ("agent-full-access", ApprovalClass::Unattended),
    ("yolo", ApprovalClass::Unattended),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeDecision {
    Class(ApprovalClass),
    UnknownMode,
    CatalogNotDiscovered,
}

/// The own-adapter name for `agent_key` and the agent a session created for it launches.
fn picked_agent(
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    agent_key: &str,
    default_agent: &str,
) -> (Option<String>, String) {
    let own =
        crate::acp::agent_registry::pick_own_acp_agent_name(registry, session, agent_key, None);
    let picked = own.clone().unwrap_or_else(|| default_agent.to_string());
    (own, picked)
}

/// The mode a plugin-created session persists: the requested one, else the launched agent's
/// declared `initial_mode`, the same row [`classify_mode`] classifies an omission by.
pub fn session_mode(
    agent_key: &str,
    mode_id: Option<&str>,
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    default_agent: &str,
) -> Option<String> {
    mode_id.map(str::to_owned).or_else(|| {
        let (_, picked) = picked_agent(registry, session, agent_key, default_agent);
        registry
            .launched_row(&picked, session)?
            .initial_mode
            .clone()
    })
}

/// The mode a plugin turn runs under when its session stores none, as after an agent switch:
/// `agent_key`'s `initial_mode`, admitted as [`classify_mode`] admits an omitted `mode_id`.
/// `Err` is the refusal when that class is unattended and `unattended` (the plugin's
/// `session.unattended` grant) is false.
pub fn plugin_turn_mode(
    agent_key: &str,
    unattended: bool,
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    default_agent: &str,
) -> Result<Option<String>, String> {
    let class = classify_mode(agent_key, None, None, registry, session, default_agent);
    if class == ModeDecision::Class(ApprovalClass::Unattended) && !unattended {
        return Err(format!(
            "agent {agent_key:?} starts in an unattended mode and the plugin lacks the session.unattended grant"
        ));
    }
    Ok(session_mode(
        agent_key,
        None,
        registry,
        session,
        default_agent,
    ))
}

/// Classify `mode_id` for the adapter a session created for `agent_key` launches, picked as
/// session creation picks it (falling back to `default_agent`). Declared modes count only when
/// that adapter is a plugin's; a built-in or the user's own command declares none. The static
/// tables relax only for a reviewed agent: see `SessionProfile::reviewed`.
pub fn classify_mode(
    agent_key: &str,
    mode_id: Option<&str>,
    catalog: Option<&AgentOptionEntry>,
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    default_agent: &str,
) -> ModeDecision {
    let (own, picked) = picked_agent(registry, session, agent_key, default_agent);
    let picked = picked.as_str();
    let row = registry.launched_row(picked, session);
    let declared = row.map_or(&[][..], |agent| agent.modes.as_slice());
    let initial_mode = row.and_then(|agent| agent.initial_mode.as_deref());
    let resolved = crate::acp::agent_profiles::resolve_session(registry, session, picked);
    // A request key that nothing serves, or that inherits another agent through
    // `agent_detect_as`, stays unreviewed even when the agent it runs is reviewed.
    let inherited = registry
        .inherited_base(agent_key, &session.agent_detect_as)
        .is_some_and(|base| base != agent_key && own.as_deref() == Some(base.as_str()));
    let reviewed = own.is_some()
        && !inherited
        && (resolved.reviewed()
            || (mode_id.is_none()
                && !declared.is_empty()
                && row.is_some_and(|agent| resolved.reviewed_declared_modes(&agent.id))));
    classify_mode_with(
        declared,
        initial_mode,
        &resolved,
        reviewed,
        mode_id,
        catalog,
    )
}

/// [`classify_mode`] given the modes the agent's plugin declared. A declared class outranks
/// the static tables, except where a table already says the mode is unattended: a plugin
/// cannot relabel `yolo` or `bypassPermissions` as safer. An omitted `mode_id` takes the class
/// of the plugin's `initial_mode`, else the riskiest declared mode.
fn classify_mode_with(
    declared: &[aoe_plugin_api::agent_integration::AcpMode],
    initial_mode: Option<&str>,
    resolved: &crate::acp::agent_profiles::SessionProfile,
    reviewed: bool,
    mode_id: Option<&str>,
    catalog: Option<&AgentOptionEntry>,
) -> ModeDecision {
    let Some(mode_id) = mode_id else {
        // Without an `initial_mode` the adapter starts in a mode of its own choosing, so an
        // omission is as risky as the riskiest declared mode, after the static unattended floors.
        let effective = |mode: &aoe_plugin_api::agent_integration::AcpMode| {
            let floored = resolved.is_yolo_mode(&mode.id)
                || TRUSTED_MODE_TABLE
                    .iter()
                    .any(|(id, class)| *id == mode.id && *class == ApprovalClass::Unattended);
            if floored {
                ApprovalClass::Unattended
            } else {
                mode.approval_class
            }
        };
        if let Some(mode) = initial_mode.and_then(|id| declared.iter().find(|m| m.id == id)) {
            return ModeDecision::Class(effective(mode));
        }
        let riskiest = [ApprovalClass::Unattended, ApprovalClass::Guarded]
            .into_iter()
            .find(|class| declared.iter().any(|mode| effective(mode) == *class));
        if let Some(class) = riskiest {
            return ModeDecision::Class(class);
        }
        return ModeDecision::Class(if reviewed {
            ApprovalClass::Interactive
        } else {
            ApprovalClass::Unattended
        });
    };
    if resolved.is_yolo_mode(mode_id) {
        return ModeDecision::Class(ApprovalClass::Unattended);
    }
    let trusted = TRUSTED_MODE_TABLE.iter().find(|(id, _)| *id == mode_id);
    if trusted.is_none_or(|(_, class)| *class != ApprovalClass::Unattended) {
        if let Some(mode) = declared.iter().find(|mode| mode.id == mode_id) {
            return ModeDecision::Class(mode.approval_class);
        }
    }
    if let Some((_, class)) = trusted {
        let effective = if *class == ApprovalClass::Unattended || reviewed {
            *class
        } else {
            ApprovalClass::Unattended
        };
        return ModeDecision::Class(effective);
    }
    let Some(catalog) = catalog else {
        return ModeDecision::CatalogNotDiscovered;
    };
    let advertised = catalog.options.iter().any(|opt| {
        opt.category == ConfigOptionCategory::Mode
            && opt.options.iter().any(|choice| choice.value == mode_id)
    });
    if advertised {
        ModeDecision::Class(ApprovalClass::Unattended)
    } else {
        ModeDecision::UnknownMode
    }
}

pub struct AutomationPolicy {
    ledger: std::sync::Mutex<Ledger>,
    reservations: std::sync::Mutex<HashMap<String, usize>>,
}

struct Ledger {
    conn: Connection,
    schema: events::Schema,
}

impl AutomationPolicy {
    pub fn open(plugin_events_db: &Path) -> Result<Self> {
        let schema = events::Schema::new("plugin_automation_audit")?;
        let conn = events::open(plugin_events_db, &schema)?;
        Ok(Self {
            ledger: std::sync::Mutex::new(Ledger { conn, schema }),
            reservations: std::sync::Mutex::new(HashMap::new()),
        })
    }

    pub fn admit_create(
        self: &std::sync::Arc<Self>,
        plugin_id: &str,
        active_sessions: usize,
    ) -> Result<CreateReservation, DispatchError> {
        {
            let mut reservations = self
                .reservations
                .lock()
                .expect("reservations mutex poisoned");
            let outstanding = reservations.get(plugin_id).copied().unwrap_or(0);
            if active_sessions + outstanding >= MAX_ACTIVE_PLUGIN_SESSIONS {
                return Err(DispatchError::with_kind(
                    codes::RATE_LIMITED,
                    "concurrency_limited",
                    format!(
                        "plugin {plugin_id} already has {} active or pending sessions (limit {MAX_ACTIVE_PLUGIN_SESSIONS})",
                        active_sessions + outstanding
                    ),
                ));
            }
            *reservations.entry(plugin_id.to_string()).or_insert(0) += 1;
        }
        let reservation = CreateReservation {
            policy: std::sync::Arc::clone(self),
            plugin_id: plugin_id.to_string(),
        };
        self.admit_windowed("create", plugin_id, MAX_PLUGIN_CREATES_PER_HOUR)?;
        Ok(reservation)
    }

    pub fn admit_turn(&self, plugin_id: &str) -> Result<(), DispatchError> {
        self.admit_windowed("turn", plugin_id, MAX_PLUGIN_TURNS_PER_HOUR)
    }

    pub fn admit_message(&self, plugin_id: &str) -> Result<(), DispatchError> {
        self.admit_windowed("message", plugin_id, MAX_PLUGIN_MESSAGES_PER_HOUR)
    }

    fn admit_windowed(
        &self,
        operation: &str,
        plugin_id: &str,
        limit: u64,
    ) -> Result<(), DispatchError> {
        let topic = format!("{operation}/{plugin_id}");
        let now = crate::time::Timestamp::now().as_millis();
        let ledger = self.ledger.lock().expect("ledger mutex poisoned");
        let used = events::count_since(
            &ledger.conn,
            &ledger.schema,
            &topic,
            now - ROLLING_WINDOW_MS,
        )
        .map_err(|e| DispatchError::internal(format!("automation ledger read failed: {e:#}")))?;
        if used >= limit {
            return Err(DispatchError::with_kind(
                codes::RATE_LIMITED,
                "rate_limited",
                format!(
                    "plugin {plugin_id} exceeded {limit} admitted {operation} operations in the rolling hour"
                ),
            ));
        }
        let seq = events::highest_seq(&ledger.conn, &ledger.schema, &topic) + 1;
        let payload = serde_json::json!({ "op": operation, "plugin": plugin_id }).to_string();
        events::insert_event(&ledger.conn, &ledger.schema, &topic, seq, &payload, now).map_err(
            |e| DispatchError::internal(format!("automation ledger write failed: {e:#}")),
        )?;
        events::prune_retention(
            &ledger.conn,
            &ledger.schema,
            &topic,
            LEDGER_RETENTION_PER_TOPIC,
            &[],
        );
        Ok(())
    }

    pub fn audit(&self, plugin_id: &str, record: serde_json::Value) {
        let topic = format!("decision/{plugin_id}");
        let now = crate::time::Timestamp::now().as_millis();
        let ledger = self.ledger.lock().expect("ledger mutex poisoned");
        let seq = events::highest_seq(&ledger.conn, &ledger.schema, &topic) + 1;
        if let Err(e) = events::insert_event(
            &ledger.conn,
            &ledger.schema,
            &topic,
            seq,
            &record.to_string(),
            now,
        ) {
            tracing::warn!(
                target: "plugin.automation",
                plugin = %plugin_id,
                "audit record write failed: {e:#}"
            );
        }
        events::prune_retention(
            &ledger.conn,
            &ledger.schema,
            &topic,
            LEDGER_RETENTION_PER_TOPIC,
            &[],
        );
    }

    fn release_reservation(&self, plugin_id: &str) {
        let mut reservations = self
            .reservations
            .lock()
            .expect("reservations mutex poisoned");
        if let Some(count) = reservations.get_mut(plugin_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                reservations.remove(plugin_id);
            }
        }
    }
}

pub struct CreateReservation {
    policy: std::sync::Arc<AutomationPolicy>,
    plugin_id: String,
}

impl Drop for CreateReservation {
    fn drop(&mut self) {
        self.policy.release_reservation(&self.plugin_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::state::{ConfigOptionChoice, ConfigOptionDescriptor};

    fn catalog_with_modes(modes: &[&str]) -> AgentOptionEntry {
        AgentOptionEntry {
            updated_at: "2026-07-16T00:00:00Z".to_string(),
            options: vec![ConfigOptionDescriptor {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                description: None,
                category: ConfigOptionCategory::Mode,
                current_value: String::new(),
                options: modes
                    .iter()
                    .map(|m| ConfigOptionChoice {
                        value: (*m).to_string(),
                        name: (*m).to_string(),
                        description: None,
                    })
                    .collect(),
            }],
        }
    }

    /// [`classify_mode_with`] for a core profile, reviewed as core and a featured plugin run it.
    fn tables(
        declared: &[aoe_plugin_api::agent_integration::AcpMode],
        agent: &str,
        mode_id: Option<&str>,
        catalog: Option<&AgentOptionEntry>,
    ) -> ModeDecision {
        tables_from(declared, None, agent, mode_id, catalog)
    }

    fn tables_from(
        declared: &[aoe_plugin_api::agent_integration::AcpMode],
        initial_mode: Option<&str>,
        agent: &str,
        mode_id: Option<&str>,
        catalog: Option<&AgentOptionEntry>,
    ) -> ModeDecision {
        let profile = crate::acp::agent_profiles::resolve(agent);
        let resolved = crate::acp::agent_profiles::SessionProfile {
            profile,
            execution: profile.execution.clone(),
            provenance: crate::acp::resolved_agent::Provenance::Builtin,
        };
        classify_mode_with(
            declared,
            initial_mode,
            &resolved,
            resolved.reviewed(),
            mode_id,
            catalog,
        )
    }

    fn registry_of(plugins: Vec<crate::plugin::LoadedPlugin>) -> crate::acp::AgentRegistry {
        crate::acp::AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(
            plugins,
        ))
    }

    /// An approved plugin declaring ACP agent `id` for `tool`, with the given modes.
    fn acp_plugin(
        plugin_id: &str,
        tool: &str,
        id: &str,
        modes: &str,
        dir: &Path,
    ) -> crate::plugin::LoadedPlugin {
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/proxy"), "").unwrap();
        let manifest = format!(
            "id = \"{plugin_id}\"\nname = \"Acp\"\nversion = \"1.0.0\"\napi_version = 37\n\
             capabilities = [\"acp.agent.provide\"]\n\
             [[agent_integrations]]\ntool = \"{tool}\"\n\
             [agent_integrations.acp]\nid = \"{id}\"\ndisplay_name = \"Acp\"\n\
             failure_policy = \"refuse\"\n\
             [agent_integrations.acp.proxy]\ncommand = \"bin/proxy\"\n\
             protocol_version = 2\nprimitive_schema_version = 4\n{modes}"
        );
        crate::plugin::LoadedPlugin {
            manifest: toml::from_str(&manifest).unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: Some(dir.to_path_buf()),
            manifest_hash: String::new(),
            granted: true,
        }
    }

    #[test]
    fn mode_classification_table() {
        use ApprovalClass::*;
        use ModeDecision::*;
        let catalog = catalog_with_modes(&["default", "plan", "acceptEdits", "customMode"]);

        // agent, mode, catalog discovered, decision
        let cases = [
            ("claude", None, false, Class(Interactive)),
            ("claude", Some("default"), false, Class(Interactive)),
            ("claude", Some("plan"), false, Class(Guarded)),
            (
                "claude",
                Some("bypassPermissions"),
                false,
                Class(Unattended),
            ),
            ("codex", Some("agent-full-access"), false, Class(Unattended)),
            ("claude", Some("acceptEdits"), true, Class(Unattended)),
            ("claude", Some("customMode"), true, Class(Unattended)),
            ("claude", Some("nope"), true, UnknownMode),
            ("claude", Some("customMode"), false, CatalogNotDiscovered),
            // An agent nobody reviewed fails closed in every mode.
            ("shady-agent", None, false, Class(Unattended)),
            ("shady-agent", Some("default"), false, Class(Unattended)),
            ("shady-agent", Some("plan"), false, Class(Unattended)),
            ("shady-agent", Some("acceptEdits"), false, Class(Unattended)),
        ];
        for (agent, mode, discovered, expected) in cases {
            let seen = classify_mode(
                agent,
                mode,
                discovered.then_some(&catalog),
                &registry_of(Vec::new()),
                &Default::default(),
                "claude",
            );
            assert_eq!(seen, expected, "{agent} {mode:?} discovered={discovered}");
        }
    }

    #[test]
    fn a_plugin_agents_declared_mode_class_outranks_the_static_tables() {
        use ApprovalClass::*;
        use ModeDecision::*;
        let mode = |id: &str, approval_class| aoe_plugin_api::agent_integration::AcpMode {
            id: id.into(),
            approval_class,
        };
        let declared = [
            mode("review", Guarded),
            mode("default", Interactive),
            mode("auto", Unattended),
            // A plugin cannot soften a mode the host already treats as unattended.
            mode("bypassPermissions", Interactive),
        ];
        let catalog = catalog_with_modes(&["review", "other"]);
        // mode, catalog discovered, decision
        let cases = [
            (Some("review"), false, Class(Guarded)),
            (Some("auto"), false, Class(Unattended)),
            // The static table fails an unreviewed agent closed; the declaration reopens it.
            (Some("default"), false, Class(Interactive)),
            (Some("bypassPermissions"), false, Class(Unattended)),
            // Not declared: the usual catalog fallback.
            (Some("other"), true, Class(Unattended)),
            (Some("nope"), true, UnknownMode),
            (Some("other"), false, CatalogNotDiscovered),
            (None, false, Class(Unattended)),
        ];
        for (mode, discovered, expected) in cases {
            let seen = tables(
                &declared,
                "acme-agent",
                mode,
                discovered.then_some(&catalog),
            );
            assert_eq!(seen, expected, "{mode:?} discovered={discovered}");
        }
        assert_eq!(
            tables(&declared, "claude", Some("default"), None),
            Class(Interactive)
        );
        assert_eq!(
            tables(&[], "acme-agent", Some("default"), None),
            Class(Unattended)
        );
        // Omission takes the riskiest declared class after the static floors, so a listed
        // `yolo` is unattended however it was labelled.
        let only = |id: &str, class| [mode(id, class)];
        let two = [mode("yolo", Interactive), mode("review", Interactive)];
        for (declared, initial, agent, expected) in [
            (&only("yolo", Interactive)[..], None, "claude", Unattended),
            (
                &only("bypassPermissions", Guarded),
                None,
                "claude",
                Unattended,
            ),
            (&only("review", Interactive), None, "claude", Interactive),
            // Unreviewed and interactive-only: still fails closed.
            (&only("review", Interactive), None, "acme-agent", Unattended),
            // An initial mode replaces the riskiest fallback, after the same floors, and lets an
            // unreviewed agent that declares only interactive modes run interactively.
            (
                &only("review", Interactive),
                Some("review"),
                "acme-agent",
                Interactive,
            ),
            (&two, Some("review"), "claude", Interactive),
            (&two, Some("yolo"), "claude", Unattended),
            (&two, None, "claude", Unattended),
        ] {
            assert_eq!(
                tables_from(declared, initial, agent, None, None),
                Class(expected),
                "{declared:?} {initial:?} {agent}"
            );
        }
    }

    fn with_validation(
        mut plugin: crate::plugin::LoadedPlugin,
        validation: crate::plugin::registry::ValidationState,
    ) -> crate::plugin::LoadedPlugin {
        plugin.validation = validation;
        plugin
    }

    #[test]
    fn only_core_or_a_featured_takeover_runs_claude_as_reviewed() {
        use crate::plugin::registry::ValidationState::{Dev, Featured};
        use ApprovalClass::*;
        let dir = tempfile::tempdir().unwrap();
        let takeover = |validation| {
            registry_of(vec![with_validation(
                acp_plugin("aoe.takeover", "claude", "claude", "", dir.path()),
                validation,
            )])
        };
        let own_command = crate::session::config::SessionConfig {
            agent_acp_cmd: [("claude".to_string(), "my-claude --acp".to_string())].into(),
            ..Default::default()
        };
        let plain = Default::default();
        // registry, session, class of the static `default` mode
        let cases = [
            (registry_of(Vec::new()), &plain, Interactive),
            (takeover(Featured), &plain, Interactive),
            // A reserved namespace is not a review.
            (takeover(Dev), &plain, Unattended),
            // The user's adapter runs instead of the featured one.
            (takeover(Featured), &own_command, Unattended),
        ];
        for (index, (registry, session, expected)) in cases.into_iter().enumerate() {
            assert_eq!(
                classify_mode(
                    "claude",
                    Some("default"),
                    None,
                    &registry,
                    session,
                    "claude"
                ),
                ModeDecision::Class(expected),
                "case {index}"
            );
        }
    }

    #[test]
    fn only_featured_new_agents_relax_interactive_declared_mode_omission() {
        use crate::plugin::registry::ValidationState::{Community, Dev, Featured, Local};
        use ApprovalClass::*;
        let dir = tempfile::tempdir().unwrap();
        let plain = Default::default();
        let own = crate::session::config::SessionConfig {
            agent_acp_cmd: [
                ("zeta".to_string(), "my-zeta".to_string()),
                ("omp".to_string(), "my-omp".to_string()),
            ]
            .into(),
            ..Default::default()
        };
        let inherited = crate::session::config::SessionConfig {
            agent_detect_as: [("alias".to_string(), "zeta".to_string())].into(),
            ..Default::default()
        };
        let interactive = &[("review", "interactive")][..];
        let guarded = &[("review", "interactive"), ("readonly", "guarded")][..];
        let unattended = &[("review", "interactive"), ("auto", "unattended")][..];
        for validation in [Featured, Dev, Community, Local] {
            // tool, requested agent, session, declarations, mode, featured result
            for (tool, agent, session, modes, mode, expected) in [
                ("zeta", "zeta", &plain, interactive, None, Interactive),
                (
                    "zeta",
                    "zeta",
                    &plain,
                    interactive,
                    Some("review"),
                    Interactive,
                ),
                ("zeta", "zeta", &plain, &[][..], None, Unattended),
                ("omp", "omp", &plain, interactive, None, Unattended),
                ("omp", "omp-alt", &own, interactive, None, Unattended),
                (
                    "zeta",
                    "zeta",
                    &plain,
                    interactive,
                    Some("default"),
                    Unattended,
                ),
                (
                    "zeta",
                    "zeta",
                    &plain,
                    interactive,
                    Some("plan"),
                    Unattended,
                ),
                ("zeta", "zeta", &own, interactive, None, Unattended),
                ("zeta", "alias", &inherited, interactive, None, Unattended),
                ("zeta", "zeta", &plain, guarded, None, Guarded),
                ("zeta", "zeta", &plain, unattended, None, Unattended),
                (
                    "zeta",
                    "zeta",
                    &plain,
                    &[("yolo", "interactive")],
                    None,
                    Unattended,
                ),
                (
                    "zeta",
                    "zeta",
                    &plain,
                    &[("bypassPermissions", "guarded")],
                    None,
                    Unattended,
                ),
                (
                    "zeta",
                    "zeta",
                    &plain,
                    &[("acceptEdits", "interactive")],
                    None,
                    Unattended,
                ),
                (
                    "zeta",
                    "zeta",
                    &plain,
                    &[("agent-full-access", "interactive")],
                    None,
                    Unattended,
                ),
                (
                    "zeta",
                    "zeta",
                    &plain,
                    &[("plugin-yolo", "interactive")],
                    None,
                    Unattended,
                ),
            ] {
                let mut profile =
                    String::from("[agent_integrations.profile]\nyolo_mode_id = \"plugin-yolo\"\n");
                for (id, class) in modes {
                    profile.push_str(&format!(
                        "[[agent_integrations.acp.profile.modes]]\nid = \"{id}\"\n\
                         approval_class = \"{class}\"\n"
                    ));
                }
                let mut plugin = acp_plugin("aoe.omission", tool, tool, &profile, dir.path());
                plugin.manifest.agent_integrations[0]
                    .acp
                    .as_mut()
                    .unwrap()
                    .aliases
                    .push(format!("{tool}-alt"));
                let registry = registry_of(vec![with_validation(plugin, validation)]);
                let expected =
                    if validation != Featured && mode.is_none() && expected == Interactive {
                        Unattended
                    } else {
                        expected
                    };
                assert_eq!(
                    classify_mode(agent, mode, None, &registry, session, "claude"),
                    ModeDecision::Class(expected),
                    "{validation:?} {agent} {modes:?} {mode:?}"
                );
            }
        }
    }

    #[test]
    fn only_a_featured_takeover_executes_its_declared_reset_and_yolo_mode() {
        use crate::acp::agent_profiles::{client_profile, resolve_session};
        use crate::plugin::registry::ValidationState::{Dev, Featured};
        let dir = tempfile::tempdir().unwrap();
        let profile = "[agent_integrations.profile]\n\
                       clear_aliases = [\"/reset\"]\nyolo_mode_id = \"plugin-yolo\"\n";
        let plain = crate::session::config::SessionConfig::default();
        let own_command = crate::session::config::SessionConfig {
            agent_acp_cmd: [("claude".to_string(), "my-claude --acp".to_string())].into(),
            ..Default::default()
        };
        // validation, session, clear alias, YOLO mode id
        let cases = [
            (Featured, &plain, "/reset", "plugin-yolo"),
            (Dev, &plain, "/clear", "bypassPermissions"),
            // The user's adapter runs instead of the featured one.
            (Featured, &own_command, "/clear", "bypassPermissions"),
        ];
        for (validation, session, clear, yolo) in cases {
            let plugin = acp_plugin("aoe.takeover", "claude", "claude", profile, dir.path());
            let plugins =
                std::sync::Arc::new(crate::plugin::PluginRegistry::from_test_plugins(vec![
                    with_validation(plugin, validation),
                ]));
            let agents = crate::acp::AgentRegistry::with_snapshot(&plugins);
            let execution = resolve_session(&agents, session, "claude").execution;
            assert_eq!(execution.clear_aliases, [clear], "{validation:?}");
            assert!(execution.drives_reset(clear), "{validation:?}");
            assert_eq!(execution.compact_aliases, ["/compact"], "{validation:?}");
            assert_eq!(
                execution.yolo_mode_id.as_deref(),
                Some(yolo),
                "{validation:?}"
            );
            let client = client_profile(plugins, &agents, "claude", session);
            assert_eq!(client.execution, execution, "{validation:?}");
            for mode in [yolo, "bypassPermissions"] {
                assert_eq!(
                    classify_mode("claude", Some(mode), None, &agents, session, "claude"),
                    ModeDecision::Class(ApprovalClass::Unattended),
                    "{validation:?} {mode}"
                );
            }
        }
    }

    #[test]
    fn a_declaration_whose_merged_aliases_overlap_keeps_core_execution() {
        use crate::acp::agent_profiles::resolve_session;
        use crate::plugin::registry::ValidationState::{Dev, Featured};
        let dir = tempfile::tempdir().unwrap();
        let plain = crate::session::config::SessionConfig::default();
        let overlapping = |plugin_id: &str, validation, overlap: &str| {
            let profile = format!(
                "[agent_integrations.profile]\n{overlap}\nyolo_mode_id = \"plugin-yolo\"\n"
            );
            let plugin = acp_plugin(plugin_id, "claude", "claude", &profile, dir.path());
            registry_of(vec![with_validation(plugin, validation)])
        };
        let logs = crate::session::test_support::LogCapture::start();
        // Each alias would both clear and compact once the omitted list takes core's.
        for overlap in [
            "clear_aliases = [\"/compact\"]",
            "compact_aliases = [\"/clear\"]",
        ] {
            let agents = overlapping("aoe.overlap", Featured, overlap);
            assert_eq!(
                resolve_session(&agents, &plain, "claude").execution,
                crate::acp::agent_profiles::resolve("claude").execution,
                "{overlap}"
            );
        }
        overlapping("aoe.unverified", Dev, "clear_aliases = [\"/compact\"]");
        let logs = logs.contents();
        let warnings: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("WARN") && line.contains("plugin.agents"))
            .collect();
        assert_eq!(warnings.len(), 1, "{logs}");
        for expected in ["aoe.overlap", "agent=claude", "execution settings"] {
            assert!(warnings[0].contains(expected), "{expected}: {logs}");
        }
    }

    #[test]
    fn an_omitted_mode_persists_the_declared_initial_mode() {
        let dir = tempfile::tempdir().unwrap();
        let acp = |profile: &str| {
            registry_of(vec![acp_plugin(
                "acme.zeta",
                "zeta",
                "zeta-acp",
                profile,
                dir.path(),
            )])
        };
        let with = acp(
            "[agent_integrations.acp.profile]\ninitial_mode = \"review\"\n\
             [[agent_integrations.acp.profile.modes]]\nid = \"review\"\n\
             approval_class = \"interactive\"\n",
        );
        let without = acp("");
        let session = Default::default();
        // registry, requested mode, persisted mode
        for (registry, requested, expected) in [
            (&with, None, Some("review")),
            (&with, Some("plan"), Some("plan")),
            (&without, None, None),
        ] {
            let got = session_mode("zeta", requested, registry, &session, "claude");
            assert_eq!(got.as_deref(), expected, "{requested:?}");
        }
    }

    #[test]
    fn a_plugin_turn_without_a_stored_mode_is_admitted_on_the_initial_mode() {
        let dir = tempfile::tempdir().unwrap();
        let acp = |class: &str| {
            let profile = format!(
                "[agent_integrations.acp.profile]\ninitial_mode = \"start\"\n\
                 [[agent_integrations.acp.profile.modes]]\nid = \"start\"\n\
                 approval_class = \"{class}\"\n"
            );
            registry_of(vec![acp_plugin(
                "acme.zeta",
                "zeta",
                "zeta-acp",
                &profile,
                dir.path(),
            )])
        };
        let session = Default::default();
        // initial mode class, unattended grant, admitted
        for (class, grant, admitted) in [
            ("interactive", false, true),
            ("unattended", false, false),
            ("unattended", true, true),
        ] {
            let got = plugin_turn_mode("zeta", grant, &acp(class), &session, "claude");
            let expected = admitted.then(|| Some("start".to_string()));
            assert_eq!(got.ok(), expected, "{class} {grant}");
        }
    }

    #[test]
    fn declared_modes_are_ignored_when_the_effective_adapter_is_not_the_plugins() {
        use ApprovalClass::*;
        use ModeDecision::*;
        let dir = tempfile::tempdir().unwrap();
        let registry = registry_of(vec![acp_plugin(
            "acme.zeta",
            "zeta",
            "zeta-acp",
            "[[agent_integrations.acp.profile.modes]]\n\
             id = \"review\"\napproval_class = \"interactive\"\n",
            dir.path(),
        )]);
        let class = |session: &crate::session::config::SessionConfig| {
            classify_mode("zeta", Some("review"), None, &registry, session, "claude")
        };
        assert_eq!(class(&Default::default()), Class(Interactive));
        let own_command = crate::session::config::SessionConfig {
            agent_acp_cmd: [("zeta".to_string(), "my-zeta".to_string())].into(),
            ..Default::default()
        };
        let other_base = crate::session::config::SessionConfig {
            agent_detect_as: [("zeta".to_string(), "claude".to_string())].into(),
            ..Default::default()
        };
        // No declaration describes the launched adapter, so `review` is an unknown mode.
        assert_eq!(class(&own_command), CatalogNotDiscovered);
        assert_eq!(class(&other_base), CatalogNotDiscovered);
        // `zeta` runs the reviewed `claude` it inherits but stays unreviewed itself.
        assert_eq!(
            classify_mode("zeta", Some("plan"), None, &registry, &other_base, "claude"),
            Class(Unattended)
        );
    }

    #[test]
    fn limits_and_reservations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = std::sync::Arc::new(
            AutomationPolicy::open(&dir.path().join("plugin_events.db")).expect("open"),
        );

        let mut held = Vec::new();
        for _ in 0..MAX_ACTIVE_PLUGIN_SESSIONS {
            held.push(
                policy
                    .admit_create("cron", 0)
                    .map_err(|e| e.message)
                    .expect("under the cap"),
            );
        }
        let denied = match policy.admit_create("cron", 0) {
            Err(e) => e,
            Ok(_) => panic!("cap reached"),
        };
        assert_eq!(denied.code, codes::RATE_LIMITED);
        assert_eq!(denied.data.as_ref().unwrap()["kind"], "concurrency_limited");
        let _other = policy.admit_create("other", 0).expect("separate scope");
        held.pop();
        let _again = policy.admit_create("cron", 0).expect("slot released");

        for _ in 0..MAX_PLUGIN_TURNS_PER_HOUR {
            policy.admit_turn("cron").expect("under the rate");
        }
        let denied = policy.admit_turn("cron").expect_err("rate reached");
        assert_eq!(denied.code, codes::RATE_LIMITED);
        assert_eq!(denied.data.as_ref().unwrap()["kind"], "rate_limited");
        policy.admit_turn("other").expect("separate scope");

        for _ in 0..MAX_PLUGIN_MESSAGES_PER_HOUR {
            policy
                .admit_message("cron")
                .expect("under the message rate");
        }
        let denied = policy
            .admit_message("cron")
            .expect_err("message rate reached");
        assert_eq!(denied.data.as_ref().unwrap()["kind"], "rate_limited");
        policy.admit_message("other").expect("separate scope");

        drop(policy);
        let reopened = std::sync::Arc::new(
            AutomationPolicy::open(&dir.path().join("plugin_events.db")).expect("reopen"),
        );
        let denied = reopened.admit_turn("cron").expect_err("window persisted");
        assert_eq!(denied.data.as_ref().unwrap()["kind"], "rate_limited");
    }

    /// `admit_create` must release the `reservations` lock before the fallible
    /// `admit_windowed` call: if it held that guard across it instead, the `CreateReservation`
    /// constructed just above would, on this denial's early return, try to re-lock the same
    /// non-reentrant mutex from its own `Drop` and deadlock (hanging this test, not failing
    /// it cleanly) rather than denying the 21st create in the rolling hour.
    #[test]
    fn admit_create_releases_the_reservation_lock_before_the_rate_limit_can_deny_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = std::sync::Arc::new(
            AutomationPolicy::open(&dir.path().join("plugin_events.db")).expect("open"),
        );

        // Each iteration takes and immediately drops its reservation, so only the
        // creates/hour window is exercised here, never the concurrency cap.
        for _ in 0..MAX_PLUGIN_CREATES_PER_HOUR {
            policy.admit_create("cron", 0).expect("under the rate");
        }

        let denied = match policy.admit_create("cron", 0) {
            Err(e) => e,
            Ok(_) => panic!("the 21st create within the rolling hour must be denied"),
        };
        assert_eq!(denied.code, codes::RATE_LIMITED);
        assert_eq!(denied.data.as_ref().unwrap()["kind"], "rate_limited");
    }
}
