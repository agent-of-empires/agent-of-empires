//! `request_access`, `request_link`, `request_adopt` and `find_session`: a session asks its user
//! for a wider `mcp.access` level, to be linked to or to adopt a session outside its reach, or
//! to search session titles. The call waits for the user's answer in the dashboard, and nothing
//! changes until they accept.

use std::sync::Arc;
use std::time::Duration;

use aoe_daemon_client::{AccessRequestKind, McpAccess};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{CallToolResult, ProgressNotificationParam, ProgressToken};
use rmcp::service::{Peer, RequestContext, RoleServer};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::control::not_found;
use super::relink::check_adopt;
use super::{caller_session_id, read_only_refusal, tool_error, McpServer};
use crate::server::access_requests::{AccessAnswer, FoundSession};
use crate::server::acp_events::{apply_status_intent, StatusPolicy};
use crate::server::api::sessions::lock_sessions_for_write;
use crate::server::state::AppState;
use crate::session::Instance;
use crate::session::Status;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RequestAccessParams {
    /// The level wanted: `tree`, `profile` or `full`.
    mcp_access: McpAccess,
    /// Why the session needs it; shown to the user.
    reason: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RequestLinkParams {
    /// The session to be linked to.
    session_id: String,
    /// Why the two need to reach each other; shown to the user.
    reason: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RequestAdoptParams {
    /// The session to take as a child.
    session_id: String,
    /// Why the session should be adopted; shown to the user.
    reason: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct FindSessionParams {
    /// Keywords for the session's title: a session matches when its title holds any of them, in
    /// any case, and the ones holding most come first. Give every spelling you can think of.
    keywords: Vec<String>,
    /// Why the session needs to find it; shown to the user.
    reason: String,
}

const MAX_KEYWORDS: usize = 8;
const MAX_KEYWORD_CHARS: usize = 50;
const MAX_FOUND: usize = 10;

/// Keywords trimmed, lowercased and deduplicated; `None` when none is usable or one is too long.
fn clean_keywords(keywords: &[String]) -> Option<Vec<String>> {
    let mut clean: Vec<String> = Vec::new();
    for keyword in keywords {
        let keyword = keyword.trim().to_lowercase();
        if keyword.is_empty() {
            continue;
        }
        if keyword.chars().count() > MAX_KEYWORD_CHARS {
            return None;
        }
        if !clean.contains(&keyword) {
            clean.push(keyword);
            if clean.len() > MAX_KEYWORDS {
                return None;
            }
        }
    }
    (!clean.is_empty() && clean.len() <= MAX_KEYWORDS).then_some(clean)
}

/// Live sessions of `asker`'s profile whose title holds any of `keywords`, the ones holding the
/// most first, `asker` itself excluded.
pub(crate) fn find_sessions(
    instances: &[Instance],
    asker: &str,
    keywords: &[String],
) -> Vec<FoundSession> {
    let Some(profile) = instances
        .iter()
        .find(|i| i.id == asker)
        .map(|i| i.source_profile.as_str())
    else {
        return Vec::new();
    };
    let mut hits: Vec<(usize, &Instance)> = instances
        .iter()
        .filter(|i| i.id != asker && live(i) && i.source_profile == profile)
        .filter_map(|i| {
            let title = i.title.to_lowercase();
            let matched = keywords
                .iter()
                .filter(|k| title.contains(k.as_str()))
                .count();
            (matched > 0).then_some((matched, i))
        })
        .collect();
    hits.sort_by_key(|hit| std::cmp::Reverse(hit.0));
    hits.into_iter()
        .take(MAX_FOUND)
        .map(|(_, i)| FoundSession {
            id: i.id.clone(),
            title: i.title.clone(),
        })
        .collect()
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct RequestOutcome {
    /// `accepted` or `denied` by the user; `unavailable` when the user accepted but the
    /// sessions no longer allowed it; `cancelled` when a newer request replaced this one;
    /// `timed_out` when the user did not answer in time (the request is withdrawn).
    status: &'static str,
    /// The level an accepted `request_access` was granted at, which may be below the one asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_access: Option<McpAccess>,
    /// What an accepted `find_session` found, at most ten sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    sessions: Option<Vec<FoundSession>>,
}

/// How long a request waits for the user before it is withdrawn.
const ANSWER_WAIT: Duration = Duration::from_secs(10 * 60);

/// Withdraws a request when its tool call ends first, whether it timed out or was cancelled.
struct Withdraw {
    state: Arc<AppState>,
    session: String,
    id: u64,
    /// The notification push, which the clear push must follow.
    notified: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Withdraw {
    fn drop(&mut self) {
        self.state.access_requests.forget(&self.session, self.id);
        let (state, session, id) = (self.state.clone(), self.session.clone(), self.id);
        let notified = self.notified.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let idle = state.access_requests.get(&session).is_none();
                restore_running(&state, &session).await;
                publish(&state).await;
                if let Some(notified) = notified {
                    let _ = notified.await;
                }
                if idle {
                    crate::server::acp_ws::trigger_access_request_clear_push(&state, &session, id)
                        .await;
                }
            });
        }
    }
}

/// Records the request once no answer is being applied for the session, so a replacement
/// cannot slip in between an accepted answer's check and its write.
async fn open_request(
    state: &Arc<AppState>,
    session: &str,
    request: AccessRequestKind,
    reason: &str,
) -> (u64, oneshot::Receiver<AccessAnswer>) {
    let _held = lock_sessions_for_write(state, &[session]).await;
    state.access_requests.set(session, request, reason)
}

async fn publish(state: &Arc<AppState>) {
    if let Err(error) = state.runtime.publish(state).await {
        tracing::debug!(target: "server.runtime", %error, "runtime publish after an access request failed");
    }
}

/// What the session asks, for the notification.
fn ask_text(request: &AccessRequestKind) -> String {
    match request {
        AccessRequestKind::Escalate { level } => {
            format!("Asks for {} access to aoe sessions", level.as_str())
        }
        AccessRequestKind::Link { .. } => "Asks to be linked to another session".to_string(),
        AccessRequestKind::Adopt { .. } => "Asks to adopt another session".to_string(),
        AccessRequestKind::Find { keywords } => {
            format!("Asks to search sessions for {}", keywords.join(", "))
        }
    }
}

/// Shows the session as waiting while its request is open, like a question to the user, and
/// running again after. Moves only between those two, so any other status stays.
async fn mark_waiting(state: &AppState, session: &str, id: u64) {
    let mut instances = state.instances.write().await;
    if state
        .access_requests
        .get(session)
        .is_none_or(|info| info.id != id)
    {
        return;
    }
    let Some(inst) = instances
        .iter_mut()
        .find(|i| i.id == session && i.status == Status::Running)
    else {
        return;
    };
    apply_status_intent(
        inst,
        StatusPolicy::Authoritative,
        Status::Waiting,
        &state.status_tx,
    );
    state.access_requests.own_waiting(session);
}

/// Moves the session back once its last request has ended, if a request had put it into
/// waiting. The check and the release happen under the lock a new request's `mark_waiting` needs.
async fn restore_running(state: &AppState, session: &str) {
    let folded =
        crate::server::acp_events::folded_sidebar_status(&state.session_service, session).await;
    let mut instances = state.instances.write().await;
    if state.access_requests.get(session).is_some()
        || !state.access_requests.release_waiting(session)
        || folded == Some(Status::Waiting)
    {
        return;
    }
    if let Some(inst) = instances
        .iter_mut()
        .find(|i| i.id == session && i.status == Status::Waiting)
    {
        apply_status_intent(
            inst,
            StatusPolicy::Authoritative,
            Status::Running,
            &state.status_tx,
        );
    }
}

/// How often a waiting call tells its client it is alive; clients abort a call that stays
/// silent for a few minutes.
const KEEPALIVE: Duration = Duration::from_secs(30);

/// Where a waiting call sends its progress, when the client asked for progress.
struct Keepalive {
    peer: Peer<RoleServer>,
    token: Option<ProgressToken>,
    /// Cancelled when the client withdraws the call.
    cancelled: CancellationToken,
}

fn keepalive(context: &RequestContext<RoleServer>) -> Option<Keepalive> {
    Some(Keepalive {
        peer: context.peer.clone(),
        token: context.meta.get_progress_token(),
        cancelled: context.ct.clone(),
    })
}

async fn answered(
    state: &Arc<AppState>,
    session: &str,
    request: (u64, oneshot::Receiver<AccessAnswer>),
    wait: Duration,
    keepalive: Option<Keepalive>,
) -> RequestOutcome {
    let (id, receiver) = request;
    let mut withdraw = Withdraw {
        state: state.clone(),
        session: session.to_string(),
        id,
        notified: None,
    };
    mark_waiting(state, session, id).await;
    publish(state).await;
    let cancelled = keepalive
        .as_ref()
        .is_some_and(|k| k.cancelled.is_cancelled());
    withdraw.notified = state
        .access_requests
        .get(session)
        .filter(|info| info.id == id && !cancelled)
        .map(|info| {
            let state = state.clone();
            let session = session.to_string();
            tokio::spawn(async move {
                crate::server::acp_ws::trigger_access_request_push(
                    &state,
                    &session,
                    &ask_text(&info.request),
                    info.id,
                )
                .await;
            })
        });
    let outcome = |status| RequestOutcome {
        status,
        mcp_access: None,
        sessions: None,
    };
    let receiver = tokio::time::timeout(wait, receiver);
    tokio::pin!(receiver);
    let mut beats = tokio::time::interval_at(tokio::time::Instant::now() + KEEPALIVE, KEEPALIVE);
    let mut sent = 0.0;
    let gone = async {
        match &keepalive {
            Some(k) => k.cancelled.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(gone);
    let mut beat: Option<tokio::task::JoinHandle<bool>> = None;
    let result = loop {
        tokio::select! {
            result = &mut receiver => break Some(result),
            () = &mut gone => break None,
            _ = beats.tick() => {
                if let Some(Keepalive { peer, token: Some(token), .. }) = &keepalive {
                    if let Some(previous) = beat.take() {
                        if !previous.is_finished() {
                            beat = Some(previous);
                            continue;
                        }
                        if !previous.await.unwrap_or(false) {
                            break None;
                        }
                    }
                    sent += 1.0;
                    let progress = ProgressNotificationParam::new(token.clone(), sent)
                        .with_message("Waiting for the user");
                    let peer = peer.clone();
                    beat = Some(tokio::spawn(async move {
                        peer.notify_progress(progress).await.is_ok()
                    }));
                }
            }
        }
    };
    if let Some(beat) = beat {
        beat.abort();
    }
    match result {
        None => outcome("cancelled"),
        Some(Err(_)) => outcome("timed_out"),
        Some(Ok(Err(_))) => outcome("cancelled"),
        Some(Ok(Ok(AccessAnswer::Accepted { level, found }))) => RequestOutcome {
            status: "accepted",
            mcp_access: level,
            sessions: found,
        },
        Some(Ok(Ok(AccessAnswer::Denied))) => outcome("denied"),
        Some(Ok(Ok(AccessAnswer::Unavailable))) => outcome("unavailable"),
    }
}

fn live(inst: &Instance) -> bool {
    !inst.is_trashed() && !inst.is_archived()
}

fn reason_of(reason: &str) -> Result<String, Box<CallToolResult>> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(Box::new(tool_error(
            "validation_failed",
            "`reason` must say why the access is needed.",
        )));
    }
    Ok(reason.to_string())
}

/// Whether `caller` may ask to be linked to `peer`: both live, unsandboxed and in one profile.
pub(super) fn check_link(
    instances: &[Instance],
    caller: &str,
    peer: &str,
) -> Result<(), Box<CallToolResult>> {
    let me = instances
        .iter()
        .find(|i| i.id == caller && live(i))
        .ok_or_else(|| Box::new(not_found(caller)))?;
    let other = instances
        .iter()
        .find(|i| i.id == peer && live(i) && i.source_profile == me.source_profile)
        .ok_or_else(|| Box::new(not_found(peer)))?;
    if peer == caller {
        return Err(Box::new(tool_error(
            "invalid_request",
            "A session is already linked to itself.",
        )));
    }
    if me.is_sandboxed() {
        return Err(Box::new(tool_error(
            "out_of_scope",
            "A sandboxed session is never linked: its reach stays inside its own tree.",
        )));
    }
    if other.is_sandboxed() {
        return Err(Box::new(not_found(peer)));
    }
    Ok(())
}

#[rmcp::tool_router(router = requests_router, vis = "pub(super)")]
impl McpServer {
    #[rmcp::tool(
        description = "Ask the user to widen this session's own `mcp.access` level (`tree`, \
            `profile` or `full`), with a reason. Waits for the user, who answers in the \
            dashboard and may grant a lower level than asked or refuse: returns `accepted` with \
            the granted `mcp_access`, `denied`, `cancelled` or `timed_out`. A new request replaces the session's earlier one. Refused \
            with `already_covered` when the level already reaches that far."
    )]
    async fn request_access(
        &self,
        Parameters(params): Parameters<RequestAccessParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<RequestOutcome>, CallToolResult> {
        if let Some(refusal) = read_only_refusal(&self.state) {
            return Err(refusal);
        }
        let Some(caller) = caller_session_id(&context) else {
            return Err(tool_error(
                "invalid_request",
                "`request_access` needs a calling session to widen.",
            ));
        };
        if params.mcp_access.is_inherit() {
            return Err(tool_error(
                "validation_failed",
                "`mcp_access` must be tree, profile or full.",
            ));
        }
        let reason = reason_of(&params.reason).map_err(|e| *e)?;
        let reach = self.reach_of(&caller).await;
        {
            let instances = self.state.instances.read().await;
            if !reach.present(&instances) {
                return Err(not_found(&caller));
            }
        }
        if reach.level.covers(params.mcp_access) {
            return Err(tool_error(
                "already_covered",
                "This session's level already reaches that far.",
            ));
        }
        if reach.sandboxed {
            return Err(tool_error(
                "out_of_scope",
                "A sandboxed session is capped at `tree`.",
            ));
        }
        let request = open_request(
            &self.state,
            &caller,
            AccessRequestKind::Escalate {
                level: params.mcp_access,
            },
            &reason,
        )
        .await;
        Ok(Json(
            answered(
                &self.state,
                &caller,
                request,
                ANSWER_WAIT,
                keepalive(&context),
            )
            .await,
        ))
    }

    #[rmcp::tool(
        description = "Ask the user to link this session to another session of its profile, so \
            each reaches the other at `tree` level without a shared parent. Waits for the \
            user, who answers in the dashboard: returns `accepted` (then `send`, `read_output` \
            and `wait_for` reach the peer), `denied`, `cancelled` or `timed_out`. The user can \
            end the link later. A new request replaces the session's earlier one; sandboxed sessions are never linked."
    )]
    async fn request_link(
        &self,
        Parameters(params): Parameters<RequestLinkParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<RequestOutcome>, CallToolResult> {
        if let Some(refusal) = read_only_refusal(&self.state) {
            return Err(refusal);
        }
        let Some(caller) = caller_session_id(&context) else {
            return Err(tool_error(
                "invalid_request",
                "`request_link` needs a calling session to link.",
            ));
        };
        let reason = reason_of(&params.reason).map_err(|e| *e)?;
        {
            let instances = self.state.instances.read().await;
            check_link(&instances, &caller, &params.session_id).map_err(|e| *e)?;
        }
        let request = open_request(
            &self.state,
            &caller,
            AccessRequestKind::Link {
                peer: params.session_id,
            },
            &reason,
        )
        .await;
        Ok(Json(
            answered(
                &self.state,
                &caller,
                request,
                ANSWER_WAIT,
                keepalive(&context),
            )
            .await,
        ))
    }

    #[rmcp::tool(
        description = "Ask the user to let this session search for another session of its \
            profile by title, for one outside its reach. `keywords` lists up to eight words: a \
            session matches when its title holds any of them, in any case, and the best \
            matches come first, so give every spelling you can think of in one call. Waits for the user, who answers in the dashboard: \
            returns `accepted` with `sessions` (up to ten, each `{id, title}`, possibly none), \
            `denied`, `cancelled` or `timed_out`. It reveals ids and titles only; to reach a \
            session, follow with `request_link` or `request_adopt`. Sandboxed sessions are \
            refused. A new request replaces the session's earlier one."
    )]
    async fn find_session(
        &self,
        Parameters(params): Parameters<FindSessionParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<RequestOutcome>, CallToolResult> {
        if let Some(refusal) = read_only_refusal(&self.state) {
            return Err(refusal);
        }
        let Some(caller) = caller_session_id(&context) else {
            return Err(tool_error(
                "invalid_request",
                "`find_session` needs a calling session to search for.",
            ));
        };
        let reason = reason_of(&params.reason).map_err(|e| *e)?;
        let Some(keywords) = clean_keywords(&params.keywords) else {
            return Err(tool_error(
                "validation_failed",
                format!(
                    "`keywords` needs 1 to {MAX_KEYWORDS} non-empty words of at most {MAX_KEYWORD_CHARS} characters."
                ),
            ));
        };
        {
            let instances = self.state.instances.read().await;
            let me = instances
                .iter()
                .find(|i| i.id == caller && live(i))
                .ok_or_else(|| not_found(&caller))?;
            if me.is_sandboxed() {
                return Err(tool_error(
                    "out_of_scope",
                    "A sandboxed session cannot search for other sessions.",
                ));
            }
        }
        let request = open_request(
            &self.state,
            &caller,
            AccessRequestKind::Find { keywords },
            &reason,
        )
        .await;
        Ok(Json(
            answered(
                &self.state,
                &caller,
                request,
                ANSWER_WAIT,
                keepalive(&context),
            )
            .await,
        ))
    }

    #[rmcp::tool(
        description = "Ask the user to let this session adopt another session of its profile as \
            a child, so it manages that session and hears from it through `send_to_parent`. Waits for \
            the user, who answers in the dashboard: returns `accepted` (the session is now a \
            child), `denied`, `unavailable` (it can no longer be adopted), `cancelled` or \
            `timed_out`. A new request replaces the session's earlier one. Refused \
            when another session manages it (`already_managed`) or it is an ancestor of the \
            caller."
    )]
    async fn request_adopt(
        &self,
        Parameters(params): Parameters<RequestAdoptParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<RequestOutcome>, CallToolResult> {
        if let Some(refusal) = read_only_refusal(&self.state) {
            return Err(refusal);
        }
        let Some(caller) = caller_session_id(&context) else {
            return Err(tool_error(
                "invalid_request",
                "`request_adopt` needs a calling session to become the manager.",
            ));
        };
        let reason = reason_of(&params.reason).map_err(|e| *e)?;
        {
            let instances = self.state.instances.read().await;
            if !check_adopt(&instances, &caller, &params.session_id).map_err(|e| *e)? {
                return Ok(Json(RequestOutcome {
                    status: "accepted",
                    mcp_access: None,
                    sessions: None,
                }));
            }
        }
        let request = open_request(
            &self.state,
            &caller,
            AccessRequestKind::Adopt {
                child: params.session_id,
            },
            &reason,
        )
        .await;
        Ok(Json(
            answered(
                &self.state,
                &caller,
                request,
                ANSWER_WAIT,
                keepalive(&context),
            )
            .await,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, profile: &str) -> Instance {
        let mut inst = Instance::new(id, "/repo");
        inst.id = id.to_string();
        inst.source_profile = profile.to_string();
        inst
    }

    #[test]
    fn a_link_needs_two_live_sessions_of_one_profile() {
        let mut gone = session("gone", "work");
        gone.trash();
        let all = [
            session("me", "work"),
            session("peer", "work"),
            session("elsewhere", "other"),
            gone,
        ];
        assert!(check_link(&all, "me", "peer").is_ok());
        for peer in ["me", "elsewhere", "gone", "missing"] {
            assert!(check_link(&all, "me", peer).is_err(), "{peer}");
        }
        assert!(check_link(&all, "missing", "peer").is_err());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_request_nobody_answers_is_withdrawn_when_its_wait_ends() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let request = state.access_requests.set(
            "a",
            AccessRequestKind::Escalate {
                level: McpAccess::Profile,
            },
            "why",
        );
        let outcome = answered(&state, "a", request, Duration::from_millis(20), None).await;
        assert_eq!(outcome.status, "timed_out");
        assert!(state.access_requests.get("a").is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_session_shows_as_waiting_only_while_its_request_is_open() {
        let _guard = crate::session::test_support::isolate_app_dir();
        for (before, native_prompt, after) in [
            (Status::Running, false, Status::Running),
            (Status::Waiting, false, Status::Waiting),
            (Status::Running, true, Status::Waiting),
        ] {
            let mut inst = Instance::new("asker", "/tmp/asker");
            inst.status = before;
            let id = inst.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            if native_prompt {
                let approval = crate::acp::permissions::build_approval(
                    crate::acp::state::ToolCall {
                        prompt: None,
                        id: "tool-1".to_string(),
                        name: "shell".to_string(),
                        kind: "execute".to_string(),
                        args_preview: r#"{"command":"echo hi"}"#.to_string(),
                        started_at: crate::time::Timestamp::now(),
                        parent_tool_call_id: None,
                        memory_recall: None,
                        diffs: Vec::new(),
                    },
                    Vec::new(),
                );
                state
                    .acp_event_store
                    .record(&id, 1, &crate::acp::Event::ApprovalRequested { approval })
                    .unwrap();
                state.acp_supervisor.hydrate_seqs([(id.clone(), 1)]);
            }
            let status = || async { state.instances.read().await[0].status };
            let request =
                state
                    .access_requests
                    .set(&id, AccessRequestKind::Link { peer: "p".into() }, "why");
            let open = state.access_requests.get(&id).unwrap();
            let outcome = tokio::spawn({
                let state = state.clone();
                let id = id.clone();
                async move { answered(&state, &id, request, Duration::from_secs(60), None).await }
            });
            let settled = |want: Status| async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while status().await != want {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .is_ok()
            };
            assert!(settled(Status::Waiting).await, "waiting while open");
            assert!(state
                .access_requests
                .resolve_if(&id, &open, AccessAnswer::Denied));
            assert_eq!(outcome.await.unwrap().status, "denied");
            restore_running(&state, &id).await;
            assert_eq!(
                status().await,
                after,
                "{before:?}, native prompt {native_prompt}"
            );
        }
    }

    #[test]
    fn a_search_matches_any_keyword_and_ranks_the_most_matches_first() {
        let mut gone = session("staging gone", "work");
        gone.trash();
        let all = [
            session("me staging", "work"),
            session("Staging main restage", "work"),
            session("staging other profile", "other"),
            session("restage only", "work"),
            session("unrelated", "work"),
            gone,
        ];
        let titles = |keywords: &[&str]| -> Vec<String> {
            let keywords: Vec<String> = keywords.iter().map(|k| k.to_string()).collect();
            find_sessions(&all, "me staging", &keywords)
                .into_iter()
                .map(|f| f.title)
                .collect()
        };
        assert_eq!(
            titles(&["restage", "staging", "owner"]),
            ["Staging main restage", "restage only"]
        );
        assert_eq!(titles(&["owner"]), Vec::<String>::new());
        assert!(find_sessions(&all, "missing", &["restage".to_string()]).is_empty());
    }

    #[test]
    fn keywords_are_trimmed_deduplicated_and_bounded() {
        let words = |list: &[&str]| -> Option<Vec<String>> {
            clean_keywords(&list.iter().map(|k| k.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            words(&[" Staging ", "staging", "", "Restage"]),
            Some(vec!["staging".to_string(), "restage".to_string()])
        );
        assert_eq!(words(&[]), None);
        assert_eq!(words(&["  "]), None);
        assert_eq!(words(&[&"x".repeat(MAX_KEYWORD_CHARS + 1)]), None);
        assert_eq!(words(&["a", "b", "c", "d", "e", "f", "g", "h", "i"]), None);
    }

    #[test]
    fn a_blank_reason_is_refused() {
        assert!(reason_of("  \n").is_err());
        assert_eq!(reason_of(" need it ").unwrap(), "need it");
    }
}
