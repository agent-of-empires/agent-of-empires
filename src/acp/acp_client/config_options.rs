//! Session config options and modes: the ACP wire mapping and the
//! dispatch that applies a requested value.

use crate::acp::state::{
    ConfigOptionCategory, ConfigOptionChoice, ConfigOptionDescriptor, Event, ModeInfo,
    MODEL_CONFIG_CATEGORY,
};
use agent_client_protocol::v1::schema::{
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOptions, SessionConfigValueId, SessionId, SessionModeState,
    SetSessionConfigOptionRequest, SetSessionModeRequest,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::Agent;
use std::collections::BTreeMap;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::connection::ConnectionState;
use super::errors::public_error_message;
use super::session_identity::{ordered_native_request, spawn_native_request, OrderedRequestResult};
use std::sync::Arc;

/// `None` when the response carried no options, so cached selectors persist.
/// An empty list is a real replacement and must propagate (#1403).
pub(super) fn config_options_event(raw: Option<Vec<SessionConfigOption>>) -> Option<Event> {
    raw.map(|raw| Event::ConfigOptionsUpdated {
        options: raw.into_iter().filter_map(map_acp_config_option).collect(),
    })
}

pub(super) fn modes_available_event(modes: &SessionModeState) -> Event {
    Event::ModesAvailable {
        current_mode_id: modes.current_mode_id.0.to_string(),
        modes: modes
            .available_modes
            .iter()
            .map(|m| ModeInfo {
                id: m.id.0.to_string(),
                name: m.name.clone(),
                description: m.description.clone(),
            })
            .collect(),
    }
}

/// The mode and effort channels a session response advertised.
#[derive(Debug, Default)]
pub(super) struct SessionChannels {
    pub(super) available_mode_ids: Option<Vec<String>>,
    pub(super) mode_config_option_id: Option<String>,
    pub(super) thought_level_config_option_id: Option<String>,
    pub(super) model_option: Option<ModelOption>,
    /// Advertised `model_config` options, id to current value.
    pub(super) model_config: BTreeMap<String, String>,
}

impl SessionChannels {
    pub(super) fn new(
        modes: Option<&SessionModeState>,
        options: Option<&[SessionConfigOption]>,
    ) -> Self {
        Self {
            available_mode_ids: modes.map(|m| {
                m.available_modes
                    .iter()
                    .map(|mode| mode.id.0.to_string())
                    .collect()
            }),
            mode_config_option_id: options.and_then(mode_config_id).map(|id| id.0.to_string()),
            thought_level_config_option_id: options
                .and_then(thought_level_config_id)
                .map(|id| id.0.to_string()),
            model_option: options.and_then(model_option),
            model_config: options.map(model_config_values).unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConfigOptionDispatchPurpose {
    Generic,
    Mode,
}

fn config_option_success_events(
    options: Vec<SessionConfigOption>,
    value: String,
    purpose: ConfigOptionDispatchPurpose,
) -> Vec<Event> {
    let mut events: Vec<_> = config_options_event(Some(options)).into_iter().collect();
    if purpose == ConfigOptionDispatchPurpose::Mode {
        events.push(Event::CurrentModeChanged {
            current_mode_id: value,
        });
    }
    events
}

pub(super) fn config_option_failure_event(
    config_id: String,
    value: String,
    reason: String,
    purpose: ConfigOptionDispatchPurpose,
) -> Event {
    match purpose {
        ConfigOptionDispatchPurpose::Generic => Event::ConfigOptionSwitchFailed {
            config_id,
            value,
            reason,
        },
        ConfigOptionDispatchPurpose::Mode => Event::ModeSwitchFailed {
            mode_id: value,
            reason,
        },
    }
}

/// The adapter's response itself supplies the option list. Its application
/// scope belongs to the SDK connection and settles at ordered native loss.
pub(super) fn dispatch_set_config_option(
    connection: &ConnectionTo<Agent>,
    state: &Arc<ConnectionState>,
    acp_session_id: &SessionId,
    config_id: String,
    value: String,
    purpose: ConfigOptionDispatchPurpose,
    event_tx: mpsc::Sender<Event>,
) {
    info!(
        target: "acp.protocol",
        "sending session/set_config_option {config_id}={value}"
    );
    let request = SetSessionConfigOptionRequest::new(
        acp_session_id.clone(),
        SessionConfigId::new(config_id.clone()),
        SessionConfigValueId::new(value.clone()),
    );
    let _ = spawn_native_request(connection, state, request, move |request| async move {
        let events = match request.wait().await {
            OrderedRequestResult::Correlated(Ok(response)) => {
                config_option_success_events(response.config_options, value, purpose)
            }
            OrderedRequestResult::Correlated(Err(error)) | OrderedRequestResult::Refused(error) => {
                warn!(target: "acp.protocol", ?error, "session/set_config_option failed");
                vec![config_option_failure_event(
                    config_id,
                    value,
                    public_error_message(&error),
                    purpose,
                )]
            }
            OrderedRequestResult::Unavailable(_) => return,
            OrderedRequestResult::Abandoned => vec![config_option_failure_event(
                config_id,
                value,
                "Config response was not observed".into(),
                purpose,
            )],
        };
        for event in events {
            let _ = event_tx.send(event).await;
        }
    });
}

/// Best-effort application of a configured default. A value the agent no
/// longer advertises is rejected and warned, never failing the caller.
/// Returns the agent's option list, or the rejection reason.
pub(super) async fn apply_config_default(
    connection: &ConnectionTo<Agent>,
    state: &Arc<ConnectionState>,
    event_tx: &mpsc::Sender<Event>,
    session_id: SessionId,
    config_id: SessionConfigId,
    value: &str,
    session_label: &str,
) -> Result<Vec<SessionConfigOption>, String> {
    info!(
        target: "acp.protocol",
        session = %session_label,
        config_id = %config_id.0,
        value,
        "applying structured view default"
    );
    let request = SetSessionConfigOptionRequest::new(
        session_id,
        config_id,
        SessionConfigValueId::new(value.to_string()),
    );
    let request = ordered_native_request(connection, state, request)
        .map_err(|_| "ACP connection unavailable".to_string())?;
    match request.wait().await {
        OrderedRequestResult::Correlated(Ok(resp)) => {
            if let Some(event) = config_options_event(Some(resp.config_options.clone())) {
                let _ = event_tx.send(event).await;
            }
            Ok(resp.config_options)
        }
        OrderedRequestResult::Correlated(Err(error)) | OrderedRequestResult::Refused(error) => {
            warn!(target: "acp.protocol", session = %session_label, ?error, "structured view default failed");
            Err(public_error_message(&error))
        }
        OrderedRequestResult::Unavailable(_) => Err("ACP connection unavailable".into()),
        OrderedRequestResult::Abandoned => Err("Config response was not observed".into()),
    }
}

/// The `category:"model_config"` selects, id to current value.
pub(super) fn model_config_values(options: &[SessionConfigOption]) -> BTreeMap<String, String> {
    options
        .iter()
        .filter(|o| o.category == Some(SessionConfigOptionCategory::ModelConfig))
        .filter_map(|o| match &o.kind {
            SessionConfigKind::Select(select) => {
                Some((o.id.0.to_string(), select.current_value.0.to_string()))
            }
            _ => None,
        })
        .collect()
}

/// First `Select` option in `category`; other kinds have no settable value.
fn select_config_id(
    options: &[SessionConfigOption],
    category: SessionConfigOptionCategory,
) -> Option<SessionConfigId> {
    options
        .iter()
        .find(|o| {
            o.category.as_ref() == Some(&category) && matches!(o.kind, SessionConfigKind::Select(_))
        })
        .map(|o| o.id.clone())
}

pub(super) fn thought_level_config_id(options: &[SessionConfigOption]) -> Option<SessionConfigId> {
    select_config_id(options, SessionConfigOptionCategory::ThoughtLevel)
}

pub(super) fn mode_config_id(options: &[SessionConfigOption]) -> Option<SessionConfigId> {
    select_config_id(options, SessionConfigOptionCategory::Mode)
}

/// The `category:"model"` select a session advertised, as last reported.
#[derive(Debug)]
pub(super) struct ModelOption {
    pub(super) id: String,
    current_value: String,
    current_name: Option<String>,
}

impl ModelOption {
    /// Whether re-sending `pick` would be a no-op. Matching the display name
    /// too spares the round-trip for aliases like `opus` that the agent
    /// reports as a canonical id; fuzzier aliases are still re-sent.
    pub(super) fn is_current(&self, pick: &str) -> bool {
        self.current_value.eq_ignore_ascii_case(pick)
            || self
                .current_name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(pick))
    }
}

pub(super) fn model_option(options: &[SessionConfigOption]) -> Option<ModelOption> {
    options.iter().find_map(|o| {
        let SessionConfigKind::Select(select) = &o.kind else {
            return None;
        };
        if o.category != Some(SessionConfigOptionCategory::Model) {
            return None;
        }
        let current = &select.current_value;
        let current_name = match &select.options {
            SessionConfigSelectOptions::Ungrouped(opts) => opts
                .iter()
                .find(|c| &c.value == current)
                .map(|c| c.name.clone()),
            SessionConfigSelectOptions::Grouped(groups) => groups
                .iter()
                .flat_map(|g| &g.options)
                .find(|c| &c.value == current)
                .map(|c| c.name.clone()),
            _ => None,
        };
        Some(ModelOption {
            id: o.id.0.to_string(),
            current_value: current.0.to_string(),
            current_name,
        })
    })
}

/// `None` for kinds the structured view does not render (all but `Select`).
pub(super) fn map_acp_config_option(option: SessionConfigOption) -> Option<ConfigOptionDescriptor> {
    let category = option.category.map(|c| match c {
        SessionConfigOptionCategory::Mode => ConfigOptionCategory::Mode,
        SessionConfigOptionCategory::Model => ConfigOptionCategory::Model,
        SessionConfigOptionCategory::ThoughtLevel => ConfigOptionCategory::ThoughtLevel,
        // A sibling of `Model`, not another model picker (#3403).
        SessionConfigOptionCategory::ModelConfig => {
            ConfigOptionCategory::Other(MODEL_CONFIG_CATEGORY.to_string())
        }
        SessionConfigOptionCategory::Other(s) => ConfigOptionCategory::Other(s),
        // Only a genuinely new named upstream variant reaches this arm.
        other => {
            warn!(
                target: "acp.protocol",
                variant = ?other,
                "unknown SessionConfigOptionCategory; treating as Other(\"\"). \
                 Bump claude-agent-acp or add a match arm.",
            );
            ConfigOptionCategory::Other(String::new())
        }
    });
    let SessionConfigKind::Select(select) = option.kind else {
        return None;
    };
    let choice =
        |o: agent_client_protocol::v1::schema::SessionConfigSelectOption| ConfigOptionChoice {
            value: o.value.0.to_string(),
            name: o.name,
            description: o.description,
        };
    let options = match select.options {
        SessionConfigSelectOptions::Ungrouped(opts) => opts.into_iter().map(choice).collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .into_iter()
            .flat_map(|g| g.options.into_iter().map(choice))
            .collect(),
        _ => Vec::new(),
    };
    Some(ConfigOptionDescriptor {
        id: option.id.0.to_string(),
        name: option.name,
        description: option.description,
        category: category.unwrap_or(ConfigOptionCategory::Other(String::new())),
        current_value: select.current_value.0.to_string(),
        options,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeSetTarget<'a> {
    ConfigOption(&'a str),
    SessionMode,
}

/// Config-option modes are authoritative when advertised. Without any mode
/// metadata, fall back to legacy `session/set_mode`.
fn resolve_mode_set_target<'a>(
    mode_id: &str,
    available_mode_ids: &Option<Vec<String>>,
    mode_config_option_id: Option<&'a str>,
) -> Option<ModeSetTarget<'a>> {
    if let Some(config_id) = mode_config_option_id {
        return Some(ModeSetTarget::ConfigOption(config_id));
    }
    let Some(ids) = available_mode_ids else {
        return Some(ModeSetTarget::SessionMode);
    };
    let normalize = |id: &str| id.replace('_', "").to_lowercase();
    let normalized = normalize(mode_id);
    ids.iter()
        .any(|id| normalize(id) == normalized)
        .then_some(ModeSetTarget::SessionMode)
}

pub(super) fn dispatch_set_mode(
    connection: &ConnectionTo<Agent>,
    state: &Arc<ConnectionState>,
    acp_session_id: &SessionId,
    mode_id: String,
    channels: &SessionChannels,
    event_tx: mpsc::Sender<Event>,
    while_prompting: bool,
) {
    let target = resolve_mode_set_target(
        &mode_id,
        &channels.available_mode_ids,
        channels.mode_config_option_id.as_deref(),
    );
    let Some(target) = target else {
        debug!(target: "acp.protocol", "skipping mode switch mode={mode_id}: not advertised");
        return;
    };
    if let ModeSetTarget::ConfigOption(config_id) = target {
        dispatch_set_config_option(
            connection,
            state,
            acp_session_id,
            config_id.to_string(),
            mode_id,
            ConfigOptionDispatchPurpose::Mode,
            event_tx,
        );
        return;
    }
    info!(
        target: "acp.protocol",
        while_prompting,
        "sending session/set_mode mode={mode_id}"
    );
    let request = SetSessionModeRequest::new(acp_session_id.clone(), mode_id.clone());
    let _ = spawn_native_request(connection, state, request, move |request| async move {
        let event = match request.wait().await {
            OrderedRequestResult::Correlated(Ok(_)) => Event::CurrentModeChanged {
                current_mode_id: mode_id,
            },
            OrderedRequestResult::Correlated(Err(error)) | OrderedRequestResult::Refused(error) => {
                warn!(target: "acp.protocol", while_prompting, ?error, "session/set_mode failed");
                Event::ModeSwitchFailed {
                    mode_id,
                    reason: public_error_message(&error),
                }
            }
            OrderedRequestResult::Unavailable(_) => return,
            OrderedRequestResult::Abandoned => Event::ModeSwitchFailed {
                mode_id,
                reason: "Mode response was not observed".into(),
            },
        };
        let _ = event_tx.send(event).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #3403: `ModelConfig` maps explicitly, without the unknown-variant warning.
    #[test]
    fn model_config_options() {
        use agent_client_protocol::v1::schema::SessionConfigSelectOption;
        let logs = crate::session::test_support::LogCapture::start();
        let mapped = map_acp_config_option(
            SessionConfigOption::select(
                "reasoning-effort",
                "Reasoning effort",
                "high",
                vec![SessionConfigSelectOption::new("high", "High")],
            )
            .category(SessionConfigOptionCategory::ModelConfig),
        )
        .unwrap();
        assert_eq!(
            mapped.category,
            ConfigOptionCategory::Other("model_config".to_string())
        );
        assert!(!logs
            .contents()
            .contains("unknown SessionConfigOptionCategory"));

        {
            use agent_client_protocol::v1::schema::SessionConfigSelectOption;
            let options = [SessionConfigOption::select(
                "model",
                "Model",
                "claude-opus-5",
                vec![
                    SessionConfigSelectOption::new("claude-opus-5", "Opus"),
                    SessionConfigSelectOption::new("claude-sonnet-5", "Sonnet"),
                ],
            )
            .category(SessionConfigOptionCategory::Model)];
            let option = model_option(&options).unwrap();
            assert_eq!(option.id, "model");
            for (pick, want) in [
                ("claude-opus-5", true),
                ("opus", true),
                ("sonnet", false),
                ("claude-sonnet-5", false),
            ] {
                assert_eq!(option.is_current(pick), want, "{pick}");
            }
        }
    }

    #[test]
    fn resolve_mode_set_target_cases() {
        use crate::acp::agent_profiles;
        let ids = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let claude = ids(&[
            "auto",
            "default",
            "acceptEdits",
            "plan",
            "bypassPermissions",
        ]);
        let codex = ids(&["read-only", "agent", "agent-full-access"]);
        let session = Some(ModeSetTarget::SessionMode);
        let claude_yolo = agent_profiles::resolve("claude")
            .yolo_mode_id
            .as_deref()
            .unwrap();
        let codex_yolo = agent_profiles::resolve("codex")
            .yolo_mode_id
            .as_deref()
            .unwrap();
        let cases = [
            // Underscore and case folding on both sides.
            ("accept_edits", &claude, None, session),
            ("PLAN", &claude, None, session),
            (
                "bypassPermissions",
                &ids(&["acceptEdits", "plan"]),
                None,
                None,
            ),
            // #1142: each profile's YOLO id must pass its adapter's guard.
            (claude_yolo, &claude, None, session),
            (codex_yolo, &codex, None, session),
            ("bypassPermissions", &codex, None, None),
            ("full-access", &codex, None, None),
            (
                "agent-full-access",
                &codex,
                Some("mode"),
                Some(ModeSetTarget::ConfigOption("mode")),
            ),
            (
                "agent-full-access",
                &None,
                Some("mode"),
                Some(ModeSetTarget::ConfigOption("mode")),
            ),
            ("plan", &None, None, session),
        ];
        for (mode, available, config_id, want) in cases {
            assert_eq!(
                resolve_mode_set_target(mode, available, config_id),
                want,
                "{mode}"
            );
        }
    }
}
