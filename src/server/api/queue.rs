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
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;

use super::acp::validate_attachments;
use super::read_only_block;
use crate::acp::protocol::PromptAttachmentUpload;
use crate::daemon::{ApiErrorCode, PromptAttachmentRef};
use crate::server::api::sessions::cityhall_block_non_structured;
use crate::server::session_service::{
    EditQueuedOutcome, QueueOutcome, QueuePersistFailed, QueueRoom, QueueSender,
    MAX_QUEUED_PROMPTS_PER_SESSION, MAX_QUEUED_TEXT_BYTES,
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
    pub ids: Vec<String>,
}

async fn session_exists(state: &AppState, id: &str) -> bool {
    state.instances.read().await.iter().any(|i| i.id == id)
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
    if !session_exists(&state, &id).await {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    }
    // A prompt may be empty only if it carries attachments (an image-only
    // follow-up). A truly empty enqueue is rejected.
    if req.text.trim().is_empty() && req.attachments.is_empty() {
        return (StatusCode::BAD_REQUEST, "empty prompt").into_response();
    }
    // Serialize replacements with a concurrent drain (#3621). The prompt
    // endpoint already holds this guard before calling buffer_and_enqueue.
    let _submission = state.session_service.prompt_submission(&id).await;
    // An in-flight retry can reach the Daemon after the original row is gone.
    if let Some(outcome) = state.session_service.recent_queue_outcome(&id, &req.id) {
        let rows = state.session_service.queued_prompts_snapshot(&id).await;
        if !rows.iter().any(|q| q.id == req.id) {
            let status = match outcome {
                QueueOutcome::Delivered => "delivered",
                QueueOutcome::Cleared => "cleared",
            };
            return Json(serde_json::json!({ "id": req.id, (status): true })).into_response();
        }
    }
    if let Some((status, msg)) = queue_refusal(
        state
            .session_service
            .check_queue_room(&id, &req.id, &req.text)
            .await,
    ) {
        return (status, msg).into_response();
    }

    // Decode, validate and capability-gate the attachments exactly as the live
    // prompt path does.
    let blobs = match validate_attachments(&state, &id, &req.attachments) {
        Ok(b) => b,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    match buffer_and_enqueue(
        &state,
        &id,
        QueuedPrompt {
            prompt_id: &req.id,
            text: req.text,
            blobs: &blobs,
            origin_device: req.origin_device,
            origin_plugin: None,
            origin_session: None,
            origin: super::prompt_origin(&headers),
            supersede_pending_turn: false,
        },
    )
    .await
    {
        Ok(entry) => (StatusCode::OK, Json(entry)).into_response(),
        Err((status, msg)) => (status, msg).into_response(),
    }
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
    pub origin_session: Option<String>,
    pub origin: crate::daemon::PromptOrigin,
    /// Drops a queued rate-limit continuation in the same durable write (#3028).
    pub supersede_pending_turn: bool,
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
        origin_session,
        origin,
        supersede_pending_turn,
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
    let queue = state.session_service.queued_prompts_snapshot(id).await;
    // Per-session buffer cap, so an undrained queue cannot grow without bound.
    // Re-enqueuing the same id replaces its blobs, so subtract what this prompt
    // already holds before checking headroom.
    if !blobs.is_empty() {
        let incoming: u64 = blobs.iter().map(|b| b.data.len() as u64).sum();
        let existing_for_prompt: u64 = state
            .acp_event_store
            .load_pending_attachments_for_ref(id, prompt_id)
            .iter()
            .map(|b| b.data.len() as u64)
            .sum();
        let session_total = state.acp_event_store.pending_attachment_bytes(id);
        let projected = session_total.saturating_sub(existing_for_prompt) + incoming;
        if projected > MAX_QUEUED_ATTACHMENT_BYTES_PER_SESSION {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "queued attachments exceed the {} MiB per-session limit",
                    MAX_QUEUED_ATTACHMENT_BYTES_PER_SESSION / (1024 * 1024)
                ),
            ));
        }
    }

    // Buffer the bytes keyed by the prompt id, then hand metadata-only refs to
    // the store. Re-enqueue is idempotent: clear any prior blobs for this id so
    // a re-post with a different attachment set replaces cleanly.
    let refs: Vec<PromptAttachmentRef> = blobs
        .iter()
        .map(|b| PromptAttachmentRef {
            id: b.id.clone(),
            kind: b.kind,
            mime_type: b.mime_type.clone(),
            name: b.name.clone(),
            size: b.data.len() as u64,
        })
        .collect();
    // Unconditional, not gated on this request carrying attachments:
    // `enqueue_prompt` replaces the row's refs with whatever came in, so a
    // re-enqueue that drops them would orphan the prior blobs against the
    // per-session cap until the 24h sweep.
    // A repost replaces the row's blobs; keep the old bytes to put back if the row is not kept.
    let replaced_blobs = if queue.iter().any(|row| row.id == prompt_id) {
        state
            .acp_event_store
            .load_pending_attachments_for_ref(id, prompt_id)
    } else {
        Vec::new()
    };
    state
        .acp_event_store
        .delete_pending_attachments_for_ref(id, prompt_id);
    for blob in blobs {
        state
            .acp_event_store
            .record_pending_attachment(id, prompt_id, blob);
    }

    let service = &state.session_service;
    let entry = if supersede_pending_turn {
        service
            .enqueue_prompt_superseding_continuation(
                id,
                prompt_id.to_string(),
                text,
                refs,
                origin_device,
                QueueSender {
                    plugin: origin_plugin,
                    session: origin_session,
                    origin,
                },
            )
            .await
    } else {
        Ok(service
            .enqueue_prompt(
                id,
                prompt_id.to_string(),
                text,
                refs,
                origin_device,
                QueueSender {
                    plugin: origin_plugin,
                    session: origin_session,
                    origin,
                },
            )
            .await)
    };
    // The blobs just buffered must not outlive a row that was never kept.
    let drop_blobs = || {
        state
            .acp_event_store
            .delete_pending_attachments_for_ref(id, prompt_id)
    };
    match entry {
        Ok(Some(entry)) => Ok(entry),
        // Session vanished between the existence check and the enqueue.
        Ok(None) => {
            drop_blobs();
            Err((StatusCode::NOT_FOUND, "session not found".to_string()))
        }
        Err(_) => {
            drop_blobs();
            for blob in &replaced_blobs {
                state
                    .acp_event_store
                    .record_pending_attachment(id, prompt_id, blob);
            }
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "the prompt could not be saved; try again".to_string(),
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
    (
        [crate::acp::SCOPED_QUEUE_CLEAR_HEADER],
        Json(state.session_service.queued_prompts_snapshot(&id).await),
    )
        .into_response()
}

/// `PATCH /api/sessions/{id}/queue/{promptId}`: replace a queued prompt's text.
pub async fn queue_edit(
    State(state): State<Arc<AppState>>,
    Path((id, prompt_id)): Path<(String, String)>,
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
        .edit_queued_prompt(&id, prompt_id, req.text)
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
    }
}

/// `DELETE /api/sessions/{id}/queue/{promptId}`: remove one queued prompt.
pub async fn queue_remove(
    State(state): State<Arc<AppState>>,
    Path((id, prompt_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    match state
        .session_service
        .remove_queued_prompt(&id, prompt_id)
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "queued prompt not found").into_response(),
        Err(error) => queue_clear_error(error),
    }
}

/// `DELETE /api/sessions/{id}/queue`: remove the supplied row ids.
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
    let Json(ClearRequest { ids }) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    match state.session_service.clear_queued_prompts(&id, ids).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => queue_clear_error(error),
    }
}

fn queue_clear_error(error: QueuePersistFailed) -> axum::response::Response {
    match error {
        QueuePersistFailed::RolledBack => super::text_error_with_code_header(
            ApiErrorCode::QueueClearNotSaved,
            "the queue clear could not be saved; try again",
        ),
        QueuePersistFailed::Unconfirmed => super::text_error_with_code_header(
            ApiErrorCode::OutcomeUnconfirmed,
            "the queue clear could not be confirmed; check the queue",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Instance;
    use std::time::Duration;

    #[tokio::test]
    async fn bulk_delete_requires_a_scope_and_cleans_only_matching_rows() {
        use crate::server::peer::ConnectionPeer;
        use axum::body::{to_bytes, Body};
        use axum::extract::ConnectInfo;
        use axum::http::{Method, Request};
        use tower::ServiceExt;

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let session = |id: &str| {
            let mut inst = Instance::new(id, "/tmp/aoe-scoped-clear");
            inst.id = id.into();
            inst.view = crate::session::View::Structured;
            inst
        };
        let state = crate::server::test_support::build_test_app_state_with_policy(
            vec![session("target"), session("other")],
            vec!["localhost".into()],
            Vec::new(),
            None,
        );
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
        let probe = request(Method::HEAD, "target", None).await.unwrap();
        let (header, scope) = crate::acp::SCOPED_QUEUE_CLEAR_HEADER;
        assert_eq!(probe.status(), StatusCode::OK);
        assert_eq!(probe.headers().get(header).unwrap(), scope);

        for (body, expected) in [
            (None, StatusCode::UNSUPPORTED_MEDIA_TYPE),
            (Some(""), StatusCode::BAD_REQUEST),
            (Some("{}"), StatusCode::UNPROCESSABLE_ENTITY),
            (Some(r#"{"ids":null}"#), StatusCode::UNPROCESSABLE_ENTITY),
            (Some(r#"{"ids":["a",2]}"#), StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            assert_eq!(
                request(Method::DELETE, "target", body)
                    .await
                    .unwrap()
                    .status(),
                expected,
                "{body:?}"
            );
        }
        for body in [r#"{"ids":[]}"#, r#"{"ids":["unknown"]}"#] {
            assert_eq!(
                request(Method::DELETE, "target", Some(body))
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
        let single = queue_remove(State(state.clone()), Path(("target".into(), "b".into())))
            .await
            .into_response();
        let bulk = request(Method::DELETE, "target", Some(r#"{"ids":["a"]}"#))
            .await
            .unwrap();
        drop(fail_writes);
        let [(code, value)] = ApiErrorCode::QueueClearNotSaved.header();
        for (prompt, refused) in [("a", bulk), ("b", single)] {
            assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(refused.headers().get(code).unwrap(), value);
            assert_eq!(
                state.session_service.recent_queue_outcome("target", prompt),
                None
            );
        }
        assert_eq!(list_ids("target").await, ["a", "b"]);

        // A replay can still be in transit when GET lists the original row.
        let replay = request(Method::POST, "target", Some(r#"{"id":"a","text":"a"}"#));
        for _ in 0..2 {
            assert_eq!(
                request(
                    Method::DELETE,
                    "target",
                    Some(r#"{"ids":["a","unknown","a"]}"#)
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
        assert_eq!(
            state
                .session_service
                .recent_queue_outcome("target", "unknown"),
            None
        );
        for (session, prompt) in [("target", "b"), ("target", "unknown"), ("other", "a")] {
            assert_eq!(pending(session, prompt)[0].data, blob(prompt).data);
        }
    }

    /// #3621: `POST /queue` rewrites an existing row's text and blobs when the
    /// client re-posts its id, so it must wait for an in-flight delivery the way
    /// an edit does; otherwise the drain sends the pre-rewrite text and then
    /// retires the row.
    #[tokio::test]
    async fn a_re_enqueue_waits_for_an_in_flight_delivery() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue-enq", "/tmp/aoe-3621-enqueue");
        inst.id = "sess-3621-enq".to_string();
        inst.view = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);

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
    }

    /// The row's origin comes from the header alone, and only the client values count.
    #[tokio::test]
    async fn a_queued_row_takes_its_origin_from_the_header_only() {
        use crate::daemon::PromptOrigin;
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let cases = [
            (Some("tui"), PromptOrigin::Tui),
            (Some("mcp"), PromptOrigin::Unknown),
            (None, PromptOrigin::Unknown),
        ];
        for (n, (header, want)) in cases.into_iter().enumerate() {
            let mut inst = Instance::new("queue-origin", "/tmp/aoe-queue-origin");
            inst.id = format!("sess-queue-origin-{n}");
            inst.view = crate::session::View::Structured;
            let id = inst.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            let mut headers = axum::http::HeaderMap::new();
            if let Some(value) = header {
                headers.insert(PromptOrigin::HEADER, value.parse().unwrap());
            }
            let response = queue_enqueue(
                State(Arc::clone(&state)),
                Path(id.clone()),
                headers,
                Ok(Json(
                    serde_json::from_value(serde_json::json!({
                        "id": "q1",
                        "text": "hello",
                        "origin": "dashboard",
                    }))
                    .unwrap(),
                )),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::OK, "{header:?}");
            let rows = state.session_service.queued_prompts_snapshot(&id).await;
            assert_eq!(rows[0].origin, want, "{header:?}");
        }
    }

    #[tokio::test]
    async fn single_removal_cancels_a_late_replay_with_or_without_a_stored_row() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue-remove", "/tmp/aoe-queue-remove");
        inst.view = crate::session::View::Structured;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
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
            let removed =
                queue_remove(State(state.clone()), Path((id.clone(), prompt.into()))).await;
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
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue-redeliver", "/tmp/aoe-5730-redeliver");
        inst.id = "sess-5730".to_string();
        inst.view = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = state.session_service.clone();
        let commands = service
            .acp_supervisor
            .test_insert_worker_cmd_recording(&id)
            .await;
        let _live = crate::acp::supervisor::test_support::save_agent_record(&id, "claude", true);
        service.acp_supervisor.test_publish_worker_attached(&id);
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
        service.acp_supervisor.test_flush_worker_commands(&id).await;
        let delivered = commands.lock().unwrap().len();
        assert_eq!(delivered, 1, "the drain delivered the prompt once");

        let removed = queue_remove(State(state.clone()), Path((id.clone(), "q1".into()))).await;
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
        service.acp_supervisor.test_flush_worker_commands(&id).await;
        assert_eq!(commands.lock().unwrap().len(), delivered);
    }

    /// #4092: the resume admission orders queue rows against the rate-limit
    /// park, so the enqueue time is the server's. A client clock, however far
    /// ahead, must not reach the row.
    #[tokio::test]
    async fn a_client_clock_never_dates_a_queued_row() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue-stamp", "/tmp/aoe-4092-stamp");
        inst.id = "sess-4092-stamp".to_string();
        inst.view = crate::session::View::Structured;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);

        let response = queue_enqueue(
            State(Arc::clone(&state)),
            Path(id.clone()),
            axum::http::HeaderMap::new(),
            Ok(Json(
                serde_json::from_value(serde_json::json!({
                    "id": "q1",
                    "text": "queued by a client with a fast clock",
                    "created_at": "2999-01-01T00:00:00Z",
                }))
                .expect("the hostile body deserialises"),
            )),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "an unknown key must not reject an older client's body"
        );
        let row = state
            .session_service
            .queued_prompts_snapshot(&id)
            .await
            .into_iter()
            .next()
            .expect("the row must land");
        let stamped = crate::time::Timestamp::parse_rfc3339(&row.created_at)
            .expect("the server stamps a readable instant");
        let skew = (stamped - crate::time::Timestamp::now())
            .whole_seconds()
            .abs();
        assert!(
            skew < 60,
            "the row carries the client's 2999 clock, {skew}s from now"
        );
    }
}
