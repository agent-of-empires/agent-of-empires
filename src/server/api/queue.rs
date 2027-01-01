//! Server-owned prompt-queue HTTP handlers.
//!
//! The daemon persists and drains the queue, so follow-ups survive client
//! reloads. Attachments ride with a queued prompt: the enqueue POST carries the
//! same `PromptAttachmentUpload` shape as `/acp/prompt`, the bytes are buffered
//! in the event store's pending-attachment table (keyed by prompt id, outside
//! the seq-keyed retention prune), and the drain reloads and forwards them. A
//! per-session byte cap bounds how much a client can buffer.

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;

use super::acp::validate_attachments;
use super::read_only_block;
use crate::acp::dispatch::PromptReceipt;
use crate::acp::protocol::PromptAttachmentUpload;
use crate::daemon::ApiErrorCode;
use crate::server::api::sessions::cityhall_block_non_structured;
use crate::server::session_service::{
    EditQueuedOutcome, PromptAdmission, QueueAdmission, QueuePersistFailed, QueueRoom, QueueSender,
    QueuedRemoval, MAX_QUEUED_PROMPTS_PER_SESSION, MAX_QUEUED_TEXT_BYTES,
};
use crate::server::AppState;

/// Cap on total queued-attachment bytes buffered per session: enough for
/// several image follow-ups while bounding what an undrained queue holds.
const MAX_QUEUED_ATTACHMENT_BYTES_PER_SESSION: u64 = 64 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct EnqueueRequest {
    /// Client-minted stable id, so an optimistic UI row reconciles against the
    /// server row and a retry does not double-queue.
    pub id: String,
    pub text: String,
    /// Optional provenance: which device queued it.
    #[serde(default)]
    pub origin_device: Option<String>,
    /// Attachments to deliver when the prompt drains. Same untrusted wire shape
    /// as `/acp/prompt`; `#[serde(default)]` keeps text-only enqueues working.
    #[serde(default)]
    pub attachments: Vec<PromptAttachmentUpload>,
}

#[derive(Debug, Deserialize)]
pub struct EditRequest {
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct ClearRequest {
    pub remove_ids: Vec<String>,
}

const QUEUE_SAVE_FAILED: &str = "the queue change could not be saved; try again";
const MAX_PROMPT_ID_BYTES: usize = 256;
// Leave room for local pending rows alongside a full server queue.
const MAX_CLEAR_IDS: usize = 2 * MAX_QUEUED_PROMPTS_PER_SESSION;

pub(super) fn validate_new_prompt_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_PROMPT_ID_BYTES {
        return Err(format!(
            "prompt id must be 1 to {MAX_PROMPT_ID_BYTES} bytes"
        ));
    }
    Ok(())
}

/// `POST /api/sessions/{id}/queue`: append a prompt to the server queue.
pub async fn queue_enqueue(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    req: Result<Json<EnqueueRequest>, JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    let Some(submission) = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
    else {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    };
    let Ok(admission) = state
        .session_service
        .check_prompt_retry(&id, Some(&req.id))
        .await
    else {
        return (StatusCode::INTERNAL_SERVER_ERROR, QUEUE_SAVE_FAILED).into_response();
    };
    if let Some(admission) = admission {
        return match admission {
            PromptAdmission::Queued(row) => Json(row).into_response(),
            PromptAdmission::Recorded(receipt) => {
                let status = match receipt {
                    PromptReceipt::Delivered => "delivered",
                    PromptReceipt::Cleared => "cleared",
                    PromptReceipt::DeliveryUnknown => "delivery_unknown",
                };
                Json(serde_json::json!({ "id": req.id, (status): true })).into_response()
            }
        };
    }
    if let Err(message) = validate_new_prompt_id(&req.id) {
        return (StatusCode::BAD_REQUEST, message).into_response();
    }
    // A prompt may be empty only if it carries attachments (an image-only
    // follow-up). A truly empty enqueue is rejected.
    if req.text.trim().is_empty() && req.attachments.is_empty() {
        return (StatusCode::BAD_REQUEST, "empty prompt").into_response();
    }
    if let Some((status, msg)) = queue_refusal(
        state
            .session_service
            .check_queue_room(&id, &req.id, &req.text)
            .await,
    ) {
        return (status, msg).into_response();
    }
    if let Some(refused) = state.session_service.undeliverable_message(&id).await {
        return refused.response();
    }

    // Decode, validate and capability-gate the attachments exactly as the live
    // prompt path does.
    let blobs = match validate_attachments(&state, &id, &req.attachments) {
        Ok(b) => b,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    tokio::spawn(async move {
        let _submission = submission;
        match buffer_and_enqueue(
            &state,
            &id,
            QueuedPrompt {
                prompt_id: &req.id,
                text: req.text,
                blobs: &blobs,
                origin_device: req.origin_device,
                origin_plugin: None,
                origin_plugin_turn: false,
                origin_session: None,
                origin: super::prompt_origin(&headers),
                admission: QueueAdmission::Explicit,
            },
        )
        .await
        {
            Ok(entry) => Json(entry).into_response(),
            Err((status, msg)) => (status, msg).into_response(),
        }
    })
    .await
    .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, QUEUE_SAVE_FAILED).into_response())
}

/// The refusal for a queue that cannot take a prompt, `None` when it can. The one mapping
/// every enqueue path answers with.
pub(crate) fn queue_refusal(room: QueueRoom) -> Option<(StatusCode, String)> {
    match room {
        QueueRoom::Available => None,
        QueueRoom::TextTooLarge => Some((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "queued prompt text exceeds the {} KiB limit",
                MAX_QUEUED_TEXT_BYTES / 1024
            ),
        )),
        QueueRoom::Full => Some((
            StatusCode::TOO_MANY_REQUESTS,
            format!("queue is full ({MAX_QUEUED_PROMPTS_PER_SESSION} prompts)"),
        )),
    }
}

/// A prompt for [`buffer_and_enqueue`].
pub(super) struct QueuedPrompt<'a> {
    pub prompt_id: &'a str,
    pub text: String,
    pub blobs: &'a [crate::acp::event_store::AttachmentBlob],
    pub origin_device: Option<String>,
    pub origin_plugin: Option<String>,
    pub origin_plugin_turn: bool,
    pub origin_session: Option<String>,
    pub origin: crate::daemon::PromptOrigin,
    pub admission: QueueAdmission,
}

/// Buffer already-validated attachment blobs under `prompt_id` and append the
/// prompt to the session's server-owned queue.
///
/// Shared by `queue_enqueue` and the prompt endpoint's `Queued` disposition, so
/// a prompt the daemon parks is byte-for-byte the queue row a client would have
/// created itself.
pub(super) async fn buffer_and_enqueue(
    state: &Arc<AppState>,
    id: &str,
    prompt: QueuedPrompt<'_>,
) -> Result<crate::daemon::QueuedPromptEntry, (StatusCode, String)> {
    let QueuedPrompt {
        prompt_id,
        text,
        blobs,
        origin_device,
        origin_plugin,
        origin_plugin_turn,
        origin_session,
        origin,
        admission,
    } = prompt;
    // Before any blob is buffered. The caller holds the session's prompt-submission guard, so
    // the room found here is still there at the enqueue below.
    if let Some(refusal) = queue_refusal(
        state
            .session_service
            .check_queue_room(id, prompt_id, &text)
            .await,
    ) {
        return Err(refusal);
    }
    if !blobs.is_empty()
        && state.instances.read().await.iter().any(|inst| {
            inst.id == id
                && inst.queued_prompts.iter().any(|row| {
                    row.id == prompt_id
                        && row
                            .attachments
                            .iter()
                            .any(|r| blobs.iter().any(|blob| blob.id == r.id))
                })
        })
    {
        // Even a referenced ID whose bytes have expired cannot be reused.
        return Err((StatusCode::INTERNAL_SERVER_ERROR, QUEUE_SAVE_FAILED.into()));
    }
    let store = &state.acp_event_store;
    match store.stage_pending_attachments(
        id,
        prompt_id,
        blobs,
        MAX_QUEUED_ATTACHMENT_BYTES_PER_SESSION,
    ) {
        Ok(true) => {}
        Ok(false) => {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "queued attachments exceed the {} MiB per-session limit",
                    MAX_QUEUED_ATTACHMENT_BYTES_PER_SESSION / (1024 * 1024)
                ),
            ));
        }
        Err(error) => {
            tracing::warn!(session = %id, %prompt_id, %error, "could not stage queued attachments");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, QUEUE_SAVE_FAILED.into()));
        }
    }

    let discard_staged = || {
        store.clean_pending_attachments(id, prompt_id, blobs.iter().map(|b| b.id.as_str()), false);
    };
    let entry = state
        .session_service
        .enqueue_prompt_durably(
            id,
            prompt_id.to_string(),
            text,
            blobs.iter().map(|blob| blob.to_ref()).collect(),
            origin_device,
            QueueSender {
                plugin: origin_plugin,
                plugin_turn: origin_plugin_turn,
                session: origin_session,
                origin,
            },
            admission,
        )
        .await;
    match entry {
        Ok(Some(entry)) => {
            store.clean_pending_attachments(
                id,
                prompt_id,
                entry.attachments.iter().map(|r| r.id.as_str()),
                true,
            );
            Ok(entry)
        }
        // Session vanished between the existence check and the enqueue.
        Ok(None) => {
            discard_staged();
            Err((StatusCode::NOT_FOUND, "session not found".to_string()))
        }
        Err(error) => {
            // An unconfirmed write may have published the staged IDs.
            if matches!(error, QueuePersistFailed::RolledBack) {
                discard_staged();
            }
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                QUEUE_SAVE_FAILED.to_string(),
            ))
        }
    }
}

/// `GET /api/sessions/{id}/queue`: the queue ordered by `seq`.
pub async fn queue_list(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    Json(state.session_service.queued_prompt_views(&id).await).into_response()
}

/// `PATCH /api/sessions/{id}/queue/{promptId}`: replace a queued prompt's text.
pub async fn queue_edit(
    State(state): State<Arc<AppState>>,
    Path((id, prompt_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    req: Result<Json<EditRequest>, JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    // Same bound as enqueue: an edit is another write of this text into the
    // session file, so it cannot be a way around the cap.
    if req.text.len() > MAX_QUEUED_TEXT_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "queued prompt text exceeds the {} KiB limit",
                MAX_QUEUED_TEXT_BYTES / 1024
            ),
        )
            .into_response();
    }
    match state
        .session_service
        .edit_queued_prompt(&id, prompt_id, req.text, super::prompt_origin(&headers))
        .await
    {
        EditQueuedOutcome::Updated => StatusCode::NO_CONTENT.into_response(),
        EditQueuedOutcome::NotFound => {
            (StatusCode::NOT_FOUND, "queued prompt not found").into_response()
        }
        // Same rule as enqueue: a row with neither text nor attachments cannot
        // be delivered, and silently discarding what the user typed is worse
        // than a 400.
        EditQueuedOutcome::WouldEmpty => (StatusCode::BAD_REQUEST, "empty prompt").into_response(),
        EditQueuedOutcome::DeliveryUnknown => (
            StatusCode::CONFLICT,
            "Delivery of this prompt is unconfirmed. Remove the row and submit the edit as a new prompt.",
        )
            .into_response(),
        EditQueuedOutcome::PersistFailed => {
            (StatusCode::INTERNAL_SERVER_ERROR, QUEUE_SAVE_FAILED).into_response()
        }
    }
}

const MAX_KEPT_REMOVALS: usize = 16;
const MAX_REMOVAL_TOKEN_BYTES: usize = 64;

fn valid_removal_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= MAX_REMOVAL_TOKEN_BYTES
}

#[derive(Debug, Deserialize)]
pub struct RemoveQuery {
    /// Names this request for `POST .../queue/{promptId}/keep`.
    removal: Option<String>,
}

/// `DELETE /api/sessions/{id}/queue/{promptId}`: remove one queued prompt.
pub async fn queue_remove(
    State(state): State<Arc<AppState>>,
    Path((id, prompt_id)): Path<(String, String)>,
    Query(RemoveQuery { removal }): Query<RemoveQuery>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if removal
        .as_deref()
        .is_some_and(|token| !valid_removal_token(token))
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("removal must be 1 to {MAX_REMOVAL_TOKEN_BYTES} bytes"),
        )
            .into_response();
    }
    match tokio::spawn(async move {
        state
            .session_service
            .remove_queued_prompt(&id, prompt_id, removal.as_deref())
            .await
    })
    .await
    {
        Ok(Ok(QueuedRemoval::Removed)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(QueuedRemoval::NotQueued)) => {
            (StatusCode::NOT_FOUND, "queued prompt not found").into_response()
        }
        Ok(Ok(QueuedRemoval::Withdrawn)) => super::text_error_with_code_header(
            ApiErrorCode::QueueRemovalWithdrawn,
            "this removal was withdrawn",
        ),
        Ok(Err(error)) => queue_clear_error(error),
        Err(_) => queue_clear_error(QueuePersistFailed::Unconfirmed),
    }
}

#[derive(Debug, Deserialize)]
pub struct KeepRequest {
    removals: Vec<String>,
}

/// `POST /api/sessions/{id}/queue/{promptId}/keep`: withdraw the named removals of one row,
/// so none of them can change it any more, and answer whether it is still queued. One the Daemon
/// does not know is removed: its enqueue may still arrive.
pub async fn queue_keep(
    State(state): State<Arc<AppState>>,
    Path((id, prompt_id)): Path<(String, String)>,
    req: Result<Json<KeepRequest>, JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let Json(KeepRequest { removals }) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    if removals.is_empty()
        || removals.len() > MAX_KEPT_REMOVALS
        || !removals.iter().all(|token| valid_removal_token(token))
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "expected 1 to {MAX_KEPT_REMOVALS} removals of 1 to {MAX_REMOVAL_TOKEN_BYTES} bytes"
            ),
        )
            .into_response();
    }
    // A Client that hangs up must not stop the write between the row and its receipt.
    match tokio::spawn(async move {
        state
            .session_service
            .keep_queued_prompt(&id, prompt_id, removals)
            .await
    })
    .await
    {
        Ok(Ok(kept)) => Json(serde_json::json!({ "queued": kept.queued, "cleared": kept.cleared }))
            .into_response(),
        Ok(Err(error)) => queue_clear_error(error),
        Err(_) => queue_clear_error(QueuePersistFailed::Unconfirmed),
    }
}

/// `PATCH /api/sessions/{id}/queue`: remove the supplied row ids.
pub async fn queue_clear(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<ClearRequest>, JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let Json(ClearRequest { remove_ids: ids }) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    if ids.len() > MAX_CLEAR_IDS || ids.iter().any(String::is_empty) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("expected at most {MAX_CLEAR_IDS} non-empty prompt IDs"),
        )
            .into_response();
    }
    match tokio::spawn(async move { state.session_service.clear_queued_prompts(&id, ids).await })
        .await
        .unwrap_or(Err(QueuePersistFailed::Unconfirmed))
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => queue_clear_error(error),
    }
}

fn queue_clear_error(error: QueuePersistFailed) -> axum::response::Response {
    match error {
        QueuePersistFailed::RolledBack => {
            super::text_error_with_code_header(ApiErrorCode::QueueClearNotSaved, QUEUE_SAVE_FAILED)
        }
        QueuePersistFailed::Unconfirmed => super::text_error_with_code_header(
            ApiErrorCode::OutcomeUnconfirmed,
            "the queue change could not be confirmed; check the queue",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Instance;
    use std::time::Duration;

    #[tokio::test]
    async fn queue_patch_requires_a_scope_and_cleans_only_matching_rows() {
        use crate::server::peer::ConnectionPeer;
        use axum::body::{to_bytes, Body};
        use axum::extract::ConnectInfo;
        use axum::http::{Method, Request};
        use tower::ServiceExt;

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let session = |id: &str| {
            let mut inst = Instance::new(id, "/tmp/aoe-scoped-clear");
            inst.id = id.into();
            inst.runtime = crate::session::View::Structured;
            inst
        };
        let state = crate::server::test_support::build_test_app_state_with_policy(
            vec![session("target"), session("other")],
            vec!["localhost".into()],
            Vec::new(),
            None,
        );
        crate::server::test_support::seed_native_rows_for_test(&state).await;
        let blob = |id: &str| crate::acp::event_store::AttachmentBlob {
            id: id.into(),
            kind: crate::daemon::PromptAttachmentKind::Resource,
            mime_type: "text/plain".into(),
            name: None,
            data: b"queued bytes".to_vec(),
        };
        for (session, prompt) in [("target", "a"), ("target", "b"), ("other", "a")] {
            let blob = blob(prompt);
            state
                .session_service
                .enqueue_prompt(
                    session,
                    prompt.into(),
                    prompt.into(),
                    vec![blob.to_ref()],
                    None,
                    QueueSender::default(),
                )
                .await
                .unwrap();
            assert!(state
                .acp_event_store
                .record_pending_attachment(session, prompt, &blob));
        }
        assert!(state.acp_event_store.record_pending_attachment(
            "target",
            "unknown",
            &blob("unknown")
        ));

        let app = crate::server::test_support::build_router_for_test(state.clone());
        let request = |method, session: &str, json: Option<&str>| {
            let mut req = Request::builder()
                .method(method)
                .uri(format!("/api/sessions/{session}/queue"))
                .header(axum::http::header::HOST, "localhost")
                .extension(ConnectInfo(ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                }));
            if json.is_some() {
                req = req.header(axum::http::header::CONTENT_TYPE, "application/json");
            }
            app.clone().oneshot(
                req.body(Body::from(json.unwrap_or_default().to_owned()))
                    .unwrap(),
            )
        };
        let list_ids = |session| {
            let response = request(Method::GET, session, None);
            async move {
                let response = response.await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = to_bytes(response.into_body(), 8192).await.unwrap();
                let rows: Vec<crate::daemon::QueuedPromptEntry> =
                    serde_json::from_slice(&body).unwrap();
                rows.into_iter().map(|row| row.id).collect::<Vec<_>>()
            }
        };
        // An older client cannot accidentally clear the whole queue.
        assert_eq!(
            request(Method::DELETE, "target", None)
                .await
                .unwrap()
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );

        let mut ids = vec!["unknown"; MAX_CLEAR_IDS];
        let at_limit = serde_json::json!({ "remove_ids": ids }).to_string();
        ids.push("a");
        let oversized = serde_json::json!({ "remove_ids": ids }).to_string();
        for (body, expected) in [
            (None, StatusCode::UNSUPPORTED_MEDIA_TYPE),
            (Some(""), StatusCode::BAD_REQUEST),
            (Some("{}"), StatusCode::UNPROCESSABLE_ENTITY),
            (
                Some(r#"{"remove_ids":null}"#),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Some(r#"{"remove_ids":["a",2]}"#),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Some(r#"{"remove_ids":["a",""]}"#),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (Some(oversized.as_str()), StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            assert_eq!(
                request(Method::PATCH, "target", body)
                    .await
                    .unwrap()
                    .status(),
                expected,
                "{body:?}"
            );
        }
        assert!(state
            .session_service
            .prompt_admission("target", "unknown")
            .await
            .is_none());
        for body in [r#"{"remove_ids":[]}"#, &at_limit] {
            assert_eq!(
                request(Method::PATCH, "target", Some(body))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NO_CONTENT
            );
        }
        assert_eq!(list_ids("target").await, ["a", "b"]);

        let storage =
            crate::session::Storage::new_unwatched(&session("target").source_profile).unwrap();
        let fail_writes = storage.fail_writes_for_test();
        let single = queue_remove(
            State(state.clone()),
            Path(("target".into(), "b".into())),
            Query(RemoveQuery { removal: None }),
        )
        .await
        .into_response();
        let bulk = request(
            Method::PATCH,
            "target",
            Some(r#"{"remove_ids":["a","late"]}"#),
        )
        .await
        .unwrap();
        drop(fail_writes);
        let [(code, value)] = ApiErrorCode::QueueClearNotSaved.header();
        for (prompt, refused) in [("a", bulk), ("b", single)] {
            assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(refused.headers().get(code).unwrap(), value);
            assert_eq!(
                to_bytes(refused.into_body(), 8192).await.unwrap(),
                QUEUE_SAVE_FAILED
            );
            assert!(matches!(
                state
                    .session_service
                    .prompt_admission("target", prompt)
                    .await,
                Some(PromptAdmission::Queued(_))
            ));
        }
        assert_eq!(list_ids("target").await, ["a", "b"]);

        assert!(state
            .session_service
            .prompt_admission("target", "late")
            .await
            .is_none());

        // A replay can still be in transit when GET lists the original row.
        let replay = request(Method::POST, "target", Some(r#"{"id":"a","text":"a"}"#));
        for _ in 0..2 {
            assert_eq!(
                request(
                    Method::PATCH,
                    "target",
                    Some(r#"{"remove_ids":["a","unknown","a"]}"#)
                )
                .await
                .unwrap()
                .status(),
                StatusCode::NO_CONTENT
            );
            assert_eq!(list_ids("target").await, ["b"]);
            assert_eq!(list_ids("other").await, ["a"]);
        }
        let late = replay.await.unwrap();
        assert_eq!(late.status(), StatusCode::OK);
        assert_eq!(list_ids("target").await, ["b"]);
        let body = to_bytes(late.into_body(), 8192).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({ "id": "a", "cleared": true })
        );
        let pending = |session, prompt| {
            state
                .acp_event_store
                .load_pending_attachments_for_ref(session, prompt)
        };
        assert!(pending("target", "a").is_empty());
        assert!(matches!(
            state
                .session_service
                .prompt_admission("target", "unknown")
                .await,
            Some(PromptAdmission::Recorded(PromptReceipt::Cleared))
        ));
        for (session, prompt) in [("target", "b"), ("target", "unknown"), ("other", "a")] {
            assert_eq!(pending(session, prompt)[0].data, blob(prompt).data);
        }
    }

    /// A retry must wait for the in-flight delivery to settle its ID.
    #[tokio::test]
    async fn a_re_enqueue_waits_for_an_in_flight_delivery() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue-enq", "/tmp/aoe-3621-enqueue");
        inst.id = "sess-3621-enq".to_string();
        inst.runtime = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::seed_native_rows_for_test(&state).await;

        // Stand in for a drain holding the session across snapshot -> send.
        let delivering = state.session_service.prompt_submission(&id).await;
        let mut claims = state.session_service.watch_submission_claims();
        let enqueue = {
            let state = Arc::clone(&state);
            let id = id.clone();
            async move {
                queue_enqueue(
                    State(state),
                    Path(id),
                    axum::http::HeaderMap::new(),
                    Ok(Json(EnqueueRequest {
                        id: "q1".to_string(),
                        text: "rewritten".to_string(),
                        origin_device: None,
                        attachments: Vec::new(),
                    })),
                )
                .await
                .into_response()
            }
        };
        tokio::pin!(enqueue);
        assert!(
            futures_util::poll!(&mut enqueue).is_pending(),
            "an enqueue must not rewrite a row a delivery has already snapshotted"
        );
        assert_eq!(
            claims
                .try_recv()
                .expect("contender reached submission claim"),
            id
        );
        drop(delivering);
        let response = tokio::time::timeout(Duration::from_secs(10), enqueue)
            .await
            .expect("the enqueue lands once the delivery releases the session");
        assert_eq!(response.status(), StatusCode::OK);
        let profile = state.instances.read().await[0].source_profile.clone();
        let disk = crate::server::test_support::load_instances_from_disk_for_test(&profile);
        let row = disk.iter().find(|row| row.id == id).unwrap();
        let [queued] = row.queued_prompts.as_slice() else {
            panic!("expected exactly one durable queue row");
        };
        assert_eq!(
            (queued.id.as_str(), queued.text.as_str()),
            ("q1", "rewritten")
        );
        assert!(row.require_resolved_acp_selection().is_err());
    }

    #[tokio::test]
    async fn a_failed_queue_edit_leaves_the_stored_and_visible_text_intact() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("queue-edit-write", "/tmp/aoe-queue-edit-write");
        row.runtime = crate::session::View::Structured;
        let id = row.id.clone();
        let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
        let service = &state.session_service;
        service
            .enqueue_prompt(
                &id,
                "q1".into(),
                "original".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .unwrap();
        let edit = || async {
            queue_edit(
                State(state.clone()),
                Path((id.clone(), "q1".into())),
                axum::http::HeaderMap::new(),
                Ok(Json(EditRequest {
                    text: "edited".into(),
                })),
            )
            .await
            .into_response()
            .status()
        };
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        {
            let _fail = crate::server::test_support::fail_session_writes_for_test("default");
            assert_eq!(edit().await, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                service.queued_prompts_snapshot(&id).await[0].text,
                "original"
            );
            assert_eq!(
                storage.load().unwrap()[0].queued_prompts[0].text,
                "original"
            );
        }
        assert_eq!(edit().await, StatusCode::NO_CONTENT);
        assert_eq!(storage.load().unwrap()[0].queued_prompts[0].text, "edited");
    }

    #[tokio::test]
    async fn keep_withdraws_a_removal_and_answers_whether_the_row_is_queued() {
        use axum::body::to_bytes;
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue-keep", "/tmp/aoe-queue-keep");
        inst.runtime = crate::session::View::Structured;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::seed_native_rows_for_test(&state).await;
        let enqueued = queue_enqueue(
            State(state.clone()),
            Path(id.clone()),
            axum::http::HeaderMap::new(),
            Ok(Json(EnqueueRequest {
                id: "q1".into(),
                text: "follow-up".into(),
                origin_device: None,
                attachments: Vec::new(),
            })),
        )
        .await;
        assert_eq!(enqueued.into_response().status(), StatusCode::OK);
        let remove = |token: &str| {
            queue_remove(
                State(state.clone()),
                Path((id.clone(), "q1".into())),
                Query(RemoveQuery {
                    removal: Some(token.into()),
                }),
            )
        };
        let keep = |tokens: Vec<String>| {
            queue_keep(
                State(state.clone()),
                Path((id.clone(), "q1".into())),
                Ok(Json(KeepRequest { removals: tokens })),
            )
        };
        let kept = |token: &str| {
            let response = keep(vec![token.to_string()]);
            async move {
                let response = response.await.into_response();
                assert_eq!(response.status(), StatusCode::OK);
                let body = to_bytes(response.into_body(), 8192).await.unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };

        // Withdrawn before it runs, a DELETE is refused and the row stays.
        assert_eq!(
            kept("t1").await,
            serde_json::json!({ "queued": true, "cleared": false })
        );
        let refused = remove("t1").await.into_response();
        let [(code, value)] = ApiErrorCode::QueueRemovalWithdrawn.header();
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        assert_eq!(refused.headers().get(code).unwrap(), value);
        assert_eq!(
            state
                .session_service
                .queued_prompts_snapshot(&id)
                .await
                .len(),
            1
        );
        // Withdrawn after it ran, keep reports the row cleared.
        assert_eq!(
            remove("t2").await.into_response().status(),
            StatusCode::NO_CONTENT
        );
        // Sent again, that DELETE repeats its answer, and so does keep.
        for _ in 0..2 {
            assert_eq!(
                kept("t2").await,
                serde_json::json!({ "queued": false, "cleared": true })
            );
            assert_eq!(
                remove("t2").await.into_response().status(),
                StatusCode::NO_CONTENT
            );
        }

        let long = "x".repeat(MAX_REMOVAL_TOKEN_BYTES + 1);
        for tokens in [
            Vec::new(),
            vec!["t".to_string(); MAX_KEPT_REMOVALS + 1],
            vec![long.clone()],
        ] {
            assert_eq!(
                keep(tokens).await.into_response().status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        for token in ["", long.as_str()] {
            assert_eq!(
                remove(token).await.into_response().status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }

    #[tokio::test]
    async fn single_removal_cancels_a_late_replay_with_or_without_a_stored_row() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue-remove", "/tmp/aoe-queue-remove");
        inst.runtime = crate::session::View::Structured;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::seed_native_rows_for_test(&state).await;
        for (prompt, expected) in [
            ("stored", StatusCode::NO_CONTENT),
            ("pending", StatusCode::NOT_FOUND),
        ] {
            let post = || {
                queue_enqueue(
                    State(state.clone()),
                    Path(id.clone()),
                    axum::http::HeaderMap::new(),
                    Ok(Json(EnqueueRequest {
                        id: prompt.into(),
                        text: "follow-up".into(),
                        origin_device: None,
                        attachments: Vec::new(),
                    })),
                )
            };
            if expected == StatusCode::NO_CONTENT {
                assert_eq!(post().await.into_response().status(), StatusCode::OK);
            }
            let replay = post();
            let removed = queue_remove(
                State(state.clone()),
                Path((id.clone(), prompt.into())),
                Query(RemoveQuery { removal: None }),
            )
            .await;
            assert_eq!(removed.into_response().status(), expected);
            let late = replay.await.into_response();
            assert_eq!(late.status(), StatusCode::OK);
            let body = axum::body::to_bytes(late.into_body(), 8192).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({ "id": prompt, "cleared": true })
            );
            assert!(state
                .session_service
                .queued_prompts_snapshot(&id)
                .await
                .is_empty());
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_re_post_of_a_delivered_id_queues_nothing() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "queue-redeliver",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let service = state.session_service.clone();
                let post = || async {
                    queue_enqueue(
                        State(Arc::clone(&state)),
                        Path(id.clone()),
                        axum::http::HeaderMap::new(),
                        Ok(Json(EnqueueRequest {
                            id: "q1".to_string(),
                            text: "follow-up".to_string(),
                            origin_device: None,
                            attachments: Vec::new(),
                        })),
                    )
                    .await
                    .into_response()
                };

                assert_eq!(post().await.status(), StatusCode::OK);
                service.drain_queued_prompts_once(&id).await;
                assert!(service.queued_prompts_snapshot(&id).await.is_empty());
                let request = live.next_prompt().await;
                assert_eq!(request["params"]["prompt"][0]["text"], "follow-up");
                live.finish_prompt(&request, None).await;
                let delivered = live
                    .native
                    .requests()
                    .iter()
                    .filter(|method| method.as_str() == "session/prompt")
                    .count();
                assert_eq!(delivered, 1);

                let removed = queue_remove(
                    State(state.clone()),
                    Path((id.clone(), "q1".into())),
                    Query(RemoveQuery { removal: None }),
                )
                .await;
                assert_eq!(removed.into_response().status(), StatusCode::NOT_FOUND);
                let response = post().await;
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["delivered"], true);
                assert!(service.queued_prompts_snapshot(&id).await.is_empty());
                service.drain_queued_prompts_once(&id).await;
                assert_eq!(
                    live.native
                        .requests()
                        .iter()
                        .filter(|method| method.as_str() == "session/prompt")
                        .count(),
                    delivered
                );
            })
        })
        .await;
    }
}
