//! Attaching a Client connection to a Session surface and detaching it again.
//!
//! The Daemon records the attachment and arbitrates the terminal surface's one `live_send`
//! writer: the first attachment holds it, another takes it over, and the previous holder
//! drops to read-only. The structured surface records any number of readers.

use std::sync::Arc;

use axum::{
    extract::{rejection::JsonRejection, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};

use super::cityhall_block_non_structured;
use crate::daemon::ApiErrorCode;
use crate::server::api::{api_error_with_code_header, find_instance};
use crate::server::surface_attachments::{
    DetachOutcome, SurfaceAttachment, SurfaceAttachmentsView, SurfaceClient, SurfaceKind,
};
use crate::server::AppState;

const MAX_CONNECTION_LEN: usize = 128;

#[derive(Debug, Deserialize)]
pub struct AttachSurfaceBody {
    pub client: SurfaceClient,
    /// Opaque id the Client gave for the connection this attachment lives on.
    pub connection: String,
    /// Take over the terminal surface's `live_send` writer from its current holder.
    #[serde(default)]
    pub takeover: bool,
}

#[derive(Debug, Deserialize)]
pub struct DetachSurfaceBody {
    pub attachment_id: String,
}

#[derive(Debug, Serialize)]
pub struct AttachSurfaceResponse {
    pub attachment: SurfaceAttachment,
    #[serde(flatten)]
    pub view: SurfaceAttachmentsView,
}

fn session_not_found_with_code() -> Response {
    let mut response = crate::server::api::session_not_found();
    response.headers_mut().insert(
        crate::daemon::ERROR_CODE_HEADER,
        axum::http::HeaderValue::from_static(ApiErrorCode::SessionNotFound.as_str()),
    );
    response
}

fn surface_unavailable(message: impl Into<String>) -> Response {
    api_error_with_code_header(ApiErrorCode::SurfaceUnavailable, message)
}

fn parse_surface(raw: &str) -> Result<SurfaceKind, Response> {
    SurfaceKind::parse(raw).ok_or_else(|| {
        surface_unavailable(format!(
            "Unknown surface {raw:?}. Use \"terminal\" or \"structured\"."
        ))
    })
}

fn validate_connection(connection: &str) -> Result<(), Response> {
    if connection.is_empty() || connection.chars().count() > MAX_CONNECTION_LEN {
        return Err(api_error_with_code_header(
            ApiErrorCode::SurfaceUnavailable,
            format!("connection must be 1 to {MAX_CONNECTION_LEN} characters."),
        ));
    }
    if connection.chars().any(char::is_control) {
        return Err(api_error_with_code_header(
            ApiErrorCode::SurfaceUnavailable,
            "connection must not contain control characters.",
        ));
    }
    Ok(())
}

/// Resolve the Session and check that its runtime serves `surface`. A worker runtime has no
/// terminal, so a terminal attach is refused with `SurfaceUnavailable`.
async fn instance_for_surface(
    state: &Arc<AppState>,
    id: &str,
    surface: SurfaceKind,
) -> Result<crate::session::Instance, Response> {
    if let Some(response) = cityhall_block_non_structured(state, id).await {
        return Err(response);
    }
    let Some(instance) = find_instance(state, id).await else {
        return Err(session_not_found_with_code());
    };
    if surface == SurfaceKind::Terminal && instance.is_structured() {
        return Err(surface_unavailable(format!(
            "This Session runs an agent worker, which has no terminal surface. Switch it to a pane runtime with POST /api/sessions/{id}/acp/disable to attach a terminal."
        )));
    }
    Ok(instance)
}

/// `POST /api/sessions/{id}/surfaces/{surface}/attach`
pub async fn attach_surface(
    State(state): State<Arc<AppState>>,
    Path((id, surface)): Path<(String, String)>,
    body: Result<Json<AttachSurfaceBody>, JsonRejection>,
) -> Response {
    if let Some(response) = crate::server::api::read_only_block(&state) {
        return response;
    }
    let surface = match parse_surface(&surface) {
        Ok(surface) => surface,
        Err(response) => return response,
    };
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    if let Err(response) = validate_connection(&body.connection) {
        return response;
    }
    if let Err(response) = instance_for_surface(&state, &id, surface).await {
        return response;
    }
    let attachments = state.surface_attachments.clone();
    let attach_id = id.clone();
    let client = body.client;
    let connection = body.connection.clone();
    let takeover = body.takeover;
    let attached = match tokio::task::spawn_blocking(move || {
        attachments.attach(&attach_id, surface, client, &connection, takeover)
    })
    .await
    {
        Ok(attached) => attached,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    (
        StatusCode::OK,
        Json(AttachSurfaceResponse {
            attachment: attached.attachment,
            view: attached.view,
        }),
    )
        .into_response()
}

/// `POST /api/sessions/{id}/surfaces/{surface}/detach`
pub async fn detach_surface(
    State(state): State<Arc<AppState>>,
    Path((id, surface)): Path<(String, String)>,
    body: Result<Json<DetachSurfaceBody>, JsonRejection>,
) -> Response {
    if let Some(response) = crate::server::api::read_only_block(&state) {
        return response;
    }
    let surface = match parse_surface(&surface) {
        Ok(surface) => surface,
        Err(response) => return response,
    };
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    if let Err(response) = instance_for_surface(&state, &id, surface).await {
        return response;
    }
    let attachments = state.surface_attachments.clone();
    let detach_id = id.clone();
    let attachment_id = body.attachment_id.clone();
    let outcome = match tokio::task::spawn_blocking(move || {
        attachments.detach(&detach_id, surface, &attachment_id)
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    match outcome {
        DetachOutcome::Detached(view) => (StatusCode::OK, Json(view)).into_response(),
        DetachOutcome::NotFound => api_error_with_code_header(
            ApiErrorCode::SurfaceAttachmentNotFound,
            "This connection is not attached to that surface.",
        ),
    }
}

/// `GET /api/sessions/{id}/surfaces/{surface}/attachments`
pub async fn list_surface_attachments(
    State(state): State<Arc<AppState>>,
    Path((id, surface)): Path<(String, String)>,
) -> Response {
    let surface = match parse_surface(&surface) {
        Ok(surface) => surface,
        Err(response) => return response,
    };
    if let Err(response) = instance_for_surface(&state, &id, surface).await {
        return response;
    }
    let attachments = state.surface_attachments.clone();
    let view_id = id.clone();
    let view = match tokio::task::spawn_blocking(move || attachments.view(&view_id, surface)).await
    {
        Ok(view) => view,
        Err(_) => {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    Json(view).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn body(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    fn attach_body(client: SurfaceClient, connection: &str, takeover: bool) -> AttachSurfaceBody {
        AttachSurfaceBody {
            client,
            connection: connection.to_string(),
            takeover,
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_attachments_share_one_writer_that_takeover_moves() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut pane = crate::session::Instance::new("attachments pane", "/tmp");
        pane.source_profile = "default".into();
        let state = crate::server::test_support::build_test_app_state(vec![pane.clone()]);
        let path = (pane.id.clone(), "terminal".to_string());

        let (status, first) = body(
            attach_surface(
                State(state.clone()),
                Path(path.clone()),
                Ok(Json(attach_body(SurfaceClient::Web, "tab-a", false))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["attachment"]["live_send"], true, "{first}");
        assert_eq!(first["attachments"].as_array().unwrap().len(), 1);
        let first_id = first["attachment"]["id"].as_str().unwrap().to_string();
        assert_eq!(first["writer"], first_id);

        let (status, second) = body(
            attach_surface(
                State(state.clone()),
                Path(path.clone()),
                Ok(Json(attach_body(SurfaceClient::Tui, "tty-b", false))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(second["attachment"]["live_send"], false, "{second}");
        assert_eq!(second["writer"], first_id, "{second}");

        // The TUI retries Attach with takeover to become the writer.
        let (status, taken) = body(
            attach_surface(
                State(state.clone()),
                Path(path.clone()),
                Ok(Json(attach_body(SurfaceClient::Tui, "tty-b", true))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{taken}");
        let second_id = taken["attachment"]["id"].as_str().unwrap().to_string();
        assert_eq!(taken["attachment"]["live_send"], true, "{taken}");
        assert_eq!(taken["writer"], second_id, "{taken}");
        assert_eq!(taken["attachments"].as_array().unwrap().len(), 2);

        let (status, listed) =
            body(list_surface_attachments(State(state.clone()), Path(path.clone())).await).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let first_entry = listed["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == first_id.as_str())
            .unwrap();
        assert_eq!(
            first_entry["live_send"], false,
            "takeover demotes the previous holder: {listed}"
        );

        let (status, after) = body(
            detach_surface(
                State(state.clone()),
                Path(path.clone()),
                Ok(Json(DetachSurfaceBody {
                    attachment_id: second_id.clone(),
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{after}");
        assert_eq!(
            after["writer"], first_id,
            "the remaining attachment takes the writer back"
        );
        assert_eq!(after["attachments"].as_array().unwrap().len(), 1);

        let (status, gone) = body(
            detach_surface(
                State(state),
                Path(path),
                Ok(Json(DetachSurfaceBody {
                    attachment_id: second_id,
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{gone}");
        assert_eq!(gone["error"], "surface_attachment_not_found", "{gone}");
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_takes_readers_and_refusals_name_their_cause() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut pane = crate::session::Instance::new("attachments structured", "/tmp");
        pane.source_profile = "default".into();
        let mut worker = crate::session::Instance::new("attachments worker", "/tmp");
        worker.source_profile = "default".into();
        worker.runtime = crate::session::View::Structured;
        let state =
            crate::server::test_support::build_test_app_state(vec![pane.clone(), worker.clone()]);

        let (status, readers) = body(
            attach_surface(
                State(state.clone()),
                Path((pane.id.clone(), "structured".into())),
                Ok(Json(attach_body(SurfaceClient::Web, "tab-a", false))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{readers}");
        assert_eq!(readers["attachment"]["live_send"], false, "{readers}");
        assert_eq!(readers["writer"], serde_json::Value::Null, "{readers}");
        let (status, both) = body(
            attach_surface(
                State(state.clone()),
                Path((pane.id.clone(), "structured".into())),
                Ok(Json(attach_body(SurfaceClient::Tui, "tty-b", false))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{both}");
        assert_eq!(both["attachments"].as_array().unwrap().len(), 2);

        // A worker runtime serves structured, but no terminal.
        let (status, refused) = body(
            attach_surface(
                State(state.clone()),
                Path((worker.id.clone(), "terminal".into())),
                Ok(Json(attach_body(SurfaceClient::Web, "tab-c", false))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(refused["error"], "surface_unavailable", "{refused}");
        let (status, worker_structured) = body(
            attach_surface(
                State(state.clone()),
                Path((worker.id.clone(), "structured".into())),
                Ok(Json(attach_body(SurfaceClient::Web, "tab-c", false))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{worker_structured}");

        let (status, unknown_surface) = body(
            attach_surface(
                State(state.clone()),
                Path((pane.id.clone(), "cards".into())),
                Ok(Json(attach_body(SurfaceClient::Web, "tab-d", false))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{unknown_surface}");
        assert_eq!(
            unknown_surface["error"], "surface_unavailable",
            "{unknown_surface}"
        );

        let (status, missing) = body(
            attach_surface(
                State(state.clone()),
                Path(("missing".into(), "structured".into())),
                Ok(Json(attach_body(SurfaceClient::Web, "tab-d", false))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
        assert_eq!(missing["error"], "not_found", "{missing}");
        let (status, empty_connection) = body(
            attach_surface(
                State(state),
                Path((pane.id.clone(), "terminal".into())),
                Ok(Json(attach_body(SurfaceClient::Web, "", false))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{empty_connection}");
        assert_eq!(
            empty_connection["error"], "surface_unavailable",
            "{empty_connection}"
        );
        Ok(())
    }
}
