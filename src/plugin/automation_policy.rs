//! Host-owned policy for plugin-driven session automation (#2897):

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use rusqlite::Connection;

use aoe_plugin_api::acp::ApprovalClass;

use crate::acp::agent_profiles::AgentProfile;
use crate::acp::option_catalog::AgentOptionEntry;
use crate::acp::state::ConfigOptionCategory;
use crate::events;
use crate::plugin::host_api::DispatchError;
use crate::plugin::protocol::codes;

pub(crate) const MAX_PLUGIN_CREATES_PER_HOUR: u64 = 20;
pub(crate) const MAX_ACTIVE_PLUGIN_SESSIONS: usize = 5;
pub(crate) const MAX_PLUGIN_TURNS_PER_HOUR: u64 = 120;
/// Separate from turns: a plugin pings sessions it did not create, one message per event.
pub(crate) const MAX_PLUGIN_MESSAGES_PER_HOUR: u64 = 600;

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
pub(crate) enum ModeDecision {
    Class(ApprovalClass),
    UnknownMode,
    CatalogNotDiscovered,
}

/// Classify `mode_id` for the adapter a session created for `agent_key` launches, picked as
/// session creation picks it (falling back to `default_agent`). Declared modes count only when
/// that adapter is a plugin's; a built-in or the user's own command declares none.
pub(crate) fn classify_mode(
    profile: &AgentProfile,
    mode_id: Option<&str>,
    catalog: Option<&AgentOptionEntry>,
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    default_agent: &str,
) -> ModeDecision {
    let picked = crate::acp::agent_registry::pick_acp_agent_name_with_default(
        registry,
        session,
        default_agent,
        agent_key,
        None,
    );
    let declared = registry
        .launched_row(&picked, session)
        .map_or(&[][..], |agent| agent.modes.as_slice());
    // An agent the host has not reviewed stays unreviewed even when the picker falls back to a
    // reviewed adapter.
    let basis = if crate::acp::agent_profiles::is_reviewed(agent_key) {
        picked.as_str()
    } else {
        agent_key
    };
    classify_mode_with(declared, basis, mode_id, catalog)
}

/// [`classify_mode`] given the modes the agent's plugin declared. A declared class outranks
/// the static tables, except where a table already says the mode is unattended: a plugin
/// cannot relabel `yolo` or `bypassPermissions` as safer.
fn classify_mode_with(
    declared: &[aoe_plugin_api::agent_integration::AcpMode],
    agent_key: &str,
    mode_id: Option<&str>,
    catalog: Option<&AgentOptionEntry>,
) -> ModeDecision {
    let profile = crate::acp::agent_profiles::resolve(agent_key);
    let reviewed = crate::acp::agent_profiles::is_reviewed(agent_key);

    let Some(mode_id) = mode_id else {
        // The adapter starts in a mode of its own choosing, so a plugin's omission is as risky
        // as the riskiest mode it declares, after the static unattended floors.
        let effective = |mode: &aoe_plugin_api::agent_integration::AcpMode| {
            let floored = profile.yolo_mode_id == Some(mode.id.as_str())
                || TRUSTED_MODE_TABLE
                    .iter()
                    .any(|(id, class)| *id == mode.id && *class == ApprovalClass::Unattended);
            if floored {
                ApprovalClass::Unattended
            } else {
                mode.approval_class
            }
        };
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
    if profile.yolo_mode_id.as_deref() == Some(mode_id) {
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
    pub(crate) fn open(plugin_events_db: &Path) -> Result<Self> {
        let schema = events::Schema::new("plugin_automation_audit")?;
        let conn = events::open(plugin_events_db, &schema)?;
        Ok(Self {
            ledger: std::sync::Mutex::new(Ledger { conn, schema }),
            reservations: std::sync::Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn admit_create(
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

    pub(crate) fn admit_turn(&self, plugin_id: &str) -> Result<(), DispatchError> {
        self.admit_windowed("turn", plugin_id, MAX_PLUGIN_TURNS_PER_HOUR)
    }

    pub(crate) fn admit_message(&self, plugin_id: &str) -> Result<(), DispatchError> {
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

    pub(crate) fn audit(&self, plugin_id: &str, record: serde_json::Value) {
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

pub(crate) struct CreateReservation {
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
            "id = \"{plugin_id}\"\nname = \"Acp\"\nversion = \"1.0.0\"\napi_version = 34\n\
             capabilities = [\"acp.agent.provide\"]\n\
             [[agent_integrations]]\ntool = \"{tool}\"\n\
             [agent_integrations.acp]\nid = \"{id}\"\ndisplay_name = \"Acp\"\n\
             failure_policy = \"refuse\"\n\
             [agent_integrations.acp.proxy]\ncommand = \"bin/proxy\"\n\
             protocol_version = 1\nprimitive_schema_version = 2\n{modes}"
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

    const DEFAULT_UNATTENDED: &str = "[[agent_integrations.acp.profile.modes]]\n\
         id = \"default\"\napproval_class = \"unattended\"\n\
         [[agent_integrations.acp.profile.modes]]\n\
         id = \"yolo\"\napproval_class = \"interactive\"\n";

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
            let seen = classify_mode_with(
                &declared,
                "acme-agent",
                mode,
                discovered.then_some(&catalog),
            );
            assert_eq!(seen, expected, "{mode:?} discovered={discovered}");
        }
        assert_eq!(
            classify_mode_with(&declared, "claude", Some("default"), None),
            Class(Interactive)
        );
        assert_eq!(
            classify_mode_with(&[], "acme-agent", Some("default"), None),
            Class(Unattended)
        );
        // Omission takes the riskiest declared class after the static floors, so a listed
        // `yolo` is unattended however it was labelled.
        let only = |id: &str, class| [mode(id, class)];
        for (declared, agent, expected) in [
            (only("yolo", Interactive), "claude", Unattended),
            (only("bypassPermissions", Guarded), "claude", Unattended),
            (only("review", Interactive), "claude", Interactive),
            // Unreviewed and interactive-only: still fails closed.
            (only("review", Interactive), "acme-agent", Unattended),
        ] {
            assert_eq!(
                classify_mode_with(&declared, agent, None, None),
                Class(expected),
                "{declared:?} {agent}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn classify_mode_reads_the_modes_a_plugin_agent_declared() {
        use ApprovalClass::*;
        use ModeDecision::*;
        let dir = tempfile::tempdir().unwrap();
        // Declared first so it reloads after the app directory is restored.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        crate::session::test_support::install_zeta_acp_plugin(
            "[[agent_integrations.acp.profile.modes]]\nid = \"review\"\n\
             approval_class = \"guarded\"\n",
        );
        let registry = crate::acp::AgentRegistry::with_defaults();
        let session = Default::default();
        assert_eq!(
            classify_mode("zeta", Some("review"), None, &registry, &session, "claude"),
            Class(Guarded)
        );
        assert_eq!(
            classify_mode("zeta", Some("other"), None, &registry, &session, "claude"),
            CatalogNotDiscovered
        );
    }

    #[test]
    fn an_approved_takeover_declares_the_modes_of_the_adapter_it_launches() {
        use ApprovalClass::*;
        use ModeDecision::*;
        let dir = tempfile::tempdir().unwrap();
        let registry = registry_of(vec![acp_plugin(
            "aoe.takeover",
            "claude",
            "claude",
            DEFAULT_UNATTENDED,
            dir.path(),
        )]);
        let session = crate::session::config::SessionConfig::default();
        let class =
            |agent, mode| classify_mode(agent, Some(mode), None, &registry, &session, "claude");
        // The takeover declares `default` unattended; the plugin cannot soften `yolo`.
        assert_eq!(class("claude", "default"), Class(Unattended));
        assert_eq!(class("claude-code", "default"), Class(Unattended));
        assert_eq!(class("claude", "yolo"), Class(Unattended));
        assert_eq!(class("claude", "plan"), Class(Guarded));
        // Omitting the mode starts the adapter in a mode the takeover declares unattended.
        assert_eq!(
            classify_mode("claude", None, None, &registry, &session, "claude"),
            Class(Unattended)
        );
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
    }

    #[test]
    fn a_request_key_without_a_row_is_classified_from_the_picked_default_agent() {
        use ApprovalClass::*;
        use ModeDecision::*;
        let dir = tempfile::tempdir().unwrap();
        let registry = registry_of(vec![acp_plugin(
            "aoe.takeover",
            "claude",
            "claude",
            DEFAULT_UNATTENDED,
            dir.path(),
        )]);
        let session = crate::session::config::SessionConfig::default();
        let class = |default_agent| {
            classify_mode(
                "no-such-tool",
                Some("default"),
                None,
                &registry,
                &session,
                default_agent,
            )
        };
        // The request key has no row, so the spawn runs the default agent's declaration.
        assert_eq!(class("claude"), Class(Unattended));
        // Without a declaration, an unreviewed request key still fails closed.
        assert_eq!(class("codex"), Class(Unattended));
    }

    #[test]
    fn a_diverted_request_key_is_classified_as_the_adapter_it_launches() {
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
        let session = crate::session::config::SessionConfig {
            agent_detect_as: [("zeta".to_string(), "claude".to_string())].into(),
            ..Default::default()
        };
        // The spawn runs `claude`, which declares no `review`, not the zeta plugin's row.
        assert_eq!(
            classify_mode("zeta", Some("review"), None, &registry, &session, "claude"),
            CatalogNotDiscovered
        );
        // `zeta` itself is unreviewed, so an unlisted mode fails closed.
        assert_eq!(
            classify_mode("zeta", Some("plan"), None, &registry, &session, "claude"),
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
