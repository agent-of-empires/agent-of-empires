//! The surface document: what a Session's runtime can serve each Client.
//!
//! A Client reads this instead of inferring a surface from `is_structured()`, so a
//! surface a runtime cannot carry is refused here rather than drawn as a dead control.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    response::IntoResponse,
    Json,
};
use serde::Serialize;

use super::{cityhall_block_non_structured, session_not_found};
use crate::server::api::find_instance;
use crate::server::AppState;
use crate::session::Instance;

/// Which process owns the agent: the persisted half of what `Instance.view` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Runtime {
    /// The agent runs in a tmux pane.
    Pane,
    /// The agent runs under a detached ACP runner.
    Worker,
}

/// What the terminal surface carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TerminalSurface {
    /// Raw keys reach the agent's own program.
    pub keys: bool,
    /// One Client holds the key writer, and another takes over from it.
    pub live_send: &'static str,
    /// Every Client reads the one stream the pane forwards.
    pub attachment: &'static str,
}

impl TerminalSurface {
    /// A pane is the only runtime with a terminal, and tmux already arbitrates its writer
    /// through the size-owner lock, so a second viewer reads instead of being refused.
    const PANE: Self = Self {
        keys: true,
        live_send: "single",
        attachment: "many",
    };
}

/// What the structured surface carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StructuredSurface {
    /// Where the transcript comes from: `worker`, `plugin` or `none`.
    pub transcript: &'static str,
    /// Where a composer prompt goes: `worker` or `none`.
    pub prompt: &'static str,
    /// Where the plan summary comes from: `worker` or `none`.
    pub plan: &'static str,
    /// How an approval is answered: `control` on a worker runtime, `plugin` where the agent's
    /// plugin answers one, and `none` where the Daemon serves no path to one.
    pub approvals: &'static str,
    /// Raw keys, which a structured surface never carries.
    pub keys: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SurfacesResponse {
    pub runtime: Runtime,
    /// Absent on a worker runtime, whose agent is a piped adapter with no terminal.
    pub terminal: Option<TerminalSurface>,
    pub structured: StructuredSurface,
}

/// What a pane runtime's plugin declares, which is all its structured surface has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct PaneFeed {
    /// The plugin feeds the Session's transcript through `sessions.transcript.append`.
    transcript: bool,
    /// The plugin answers an approval: the Daemon's approval broker publishes its reply file
    /// and sends its declared keys.
    approvals: bool,
}

/// The surfaces a runtime serves. A worker runtime owns the event log every Client folds from,
/// so it answers every structured capability; a pane runtime's structured surface is only what
/// its plugin observes, because core parses no provider transcript, a pane prompt is queued,
/// and a pane integration's prompt is answered in process by the TUI alone.
fn surfaces(runtime: Runtime, pane: PaneFeed) -> SurfacesResponse {
    match runtime {
        Runtime::Worker => SurfacesResponse {
            runtime,
            terminal: None,
            structured: StructuredSurface {
                transcript: "worker",
                prompt: "worker",
                plan: "worker",
                approvals: "control",
                keys: false,
            },
        },
        Runtime::Pane => SurfacesResponse {
            runtime,
            terminal: Some(TerminalSurface::PANE),
            structured: StructuredSurface {
                transcript: if pane.transcript { "plugin" } else { "none" },
                // Every prompt to a pane is queued today, so no composer reaches one yet.
                prompt: "none",
                plan: "none",
                // The Daemon's approval broker answers a pane prompt through the plugin, so a
                // Client reaches the same nonce the TUI does.
                approvals: if pane.approvals { "plugin" } else { "none" },
                keys: false,
            },
        },
    }
}

fn surfaces_for(instance: &Instance) -> SurfacesResponse {
    let runtime = if instance.is_structured() {
        Runtime::Worker
    } else {
        Runtime::Pane
    };
    let pane = if runtime == Runtime::Pane {
        PaneFeed {
            transcript: crate::plugin::agent_integration::transcript_provided(instance),
            approvals: crate::plugin::agent_integration::replies_configured(instance),
        }
    } else {
        PaneFeed::default()
    };
    surfaces(runtime, pane)
}

/// What this Session's runtime serves each Client. Derived from the runtime rather than a
/// report, so a read of a surface document touches no instance directory.
pub async fn session_surfaces(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    match find_instance(&state, &id).await {
        Some(instance) => Json(surfaces_for(&instance)).into_response(),
        // The guard above reads `state.instances` separately, so a Session removed in between
        // lands here; CityHall answers 403 for an id that matches no Session.
        None if state.cityhall_mode => crate::server::api::cityhall_response(),
        None => {
            // The refusal names the missing Session through its ApiErrorCode so a Client can
            // tell it apart from a generic 404.
            let mut response = session_not_found();
            let (name, value) = crate::daemon::ApiErrorCode::SessionNotFound.header()[0];
            if let Ok(value) = axum::http::HeaderValue::from_str(value) {
                response.headers_mut().insert(name, value);
            }
            response
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_runtime_serves_structured_only_however_the_plugin_declares() {
        // A worker's agent is a piped adapter, so no declaration can buy it a terminal.
        for pane in [
            PaneFeed {
                transcript: true,
                approvals: true,
            },
            PaneFeed::default(),
        ] {
            let value = serde_json::to_value(surfaces(Runtime::Worker, pane)).unwrap();
            assert_eq!(value["runtime"], "worker");
            assert_eq!(value["terminal"], serde_json::Value::Null);
            assert_eq!(value["structured"]["transcript"], "worker");
            assert_eq!(value["structured"]["prompt"], "worker");
            assert_eq!(value["structured"]["plan"], "worker");
            assert_eq!(value["structured"]["approvals"], "control");
            assert_eq!(value["structured"]["keys"], false);
        }
    }

    #[test]
    fn a_pane_runtime_serves_a_terminal_and_names_what_its_plugin_feeds() {
        for (feed, transcript, approvals) in [
            (
                PaneFeed {
                    transcript: true,
                    approvals: true,
                },
                "plugin",
                "plugin",
            ),
            (
                PaneFeed {
                    transcript: true,
                    approvals: false,
                },
                "plugin",
                "none",
            ),
            (
                PaneFeed {
                    transcript: false,
                    approvals: true,
                },
                "none",
                "plugin",
            ),
            (PaneFeed::default(), "none", "none"),
        ] {
            let value = serde_json::to_value(surfaces(Runtime::Pane, feed)).unwrap();
            assert_eq!(value["runtime"], "pane");
            assert_eq!(value["terminal"]["keys"], true);
            assert_eq!(value["terminal"]["live_send"], "single");
            assert_eq!(value["terminal"]["attachment"], "many");
            assert_eq!(value["structured"]["transcript"], transcript);
            // Nothing carries a pane's composer prompt yet: every prompt to one is queued.
            assert_eq!(value["structured"]["prompt"], "none");
            assert_eq!(value["structured"]["plan"], "none");
            assert_eq!(value["structured"]["approvals"], approvals);
            assert_eq!(value["structured"]["keys"], false);
        }
    }
}
