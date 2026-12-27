//! The home terminal: host shells of no Session, for any signed-in Client of a writable Daemon.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::daemon::{
    ApiErrorCode, CloseHomeTerminalBody, HomeTerminal, HomeTerminalBody, HomeTerminals,
    TerminalTargetStatus,
};
use crate::server::live_ws::TerminalIndexQuery;
use crate::server::pane::MAX_TERMINAL_INDEX;
use crate::server::AppState;
use crate::tmux::home_terminal;

/// Why this Daemon offers no home terminal, or not one at `index`. The live socket asks too.
pub(crate) fn refusal(state: &AppState, index: u32) -> Option<Response> {
    if state.read_only {
        return Some(super::read_only_response());
    }
    if let Some(response) = super::cityhall_block(state) {
        return Some(response);
    }
    (index > MAX_TERMINAL_INDEX).then(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "index_out_of_range"})),
        )
            .into_response()
    })
}

pub(crate) async fn start(
    index: u32,
    size: Option<(u16, u16)>,
    only_if_running: bool,
) -> Result<home_terminal::Opened, Response> {
    let opened =
        tokio::task::spawn_blocking(move || home_terminal::open(index, size, only_if_running))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|opened| opened);
    opened.map_err(|error| {
        if error.is::<crate::session::PaneNotRunning>() {
            let code = ApiErrorCode::SessionNotRunning;
            return super::api_error_with_code_header(code, "The home terminal is not running");
        }
        tracing::warn!(target: "http.api.sessions", index, "home terminal failed: {error:#}");
        let code = ApiErrorCode::PluginTerminalFailed;
        super::api_error_with_code_header(code, format!("{error:#}"))
    })
}

/// `GET /api/home-terminal`: the running shells.
pub async fn list_home_terminals(State(state): State<Arc<AppState>>) -> Response {
    if let Some(response) = refusal(&state, 0) {
        return response;
    }
    let list = || {
        let running = home_terminal::running()?;
        let first = running.contains(&0);
        let tmux_session = first.then(|| home_terminal::session_name(0)).transpose()?;
        anyhow::Ok(HomeTerminals {
            running,
            tmux_session,
        })
    };
    match tokio::task::spawn_blocking(list).await {
        Ok(Ok(shells)) => Json(shells).into_response(),
        Ok(Err(error)) => {
            tracing::warn!(target: "http.api.sessions", "home terminals not listed: {error:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `POST /api/home-terminal?index=N`: shell N, started if it isn't running.
pub async fn open_home_terminal(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TerminalIndexQuery>,
    body: Option<Json<HomeTerminalBody>>,
) -> Response {
    if let Some(response) = refusal(&state, query.index) {
        return response;
    }
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let size = body.size.map(|s| (s.cols.get(), s.rows.get()));
    match start(query.index, size, body.only_if_running).await {
        Ok(opened) => Json(HomeTerminal {
            tmux_session: opened.tmux_session,
            input_pane: opened.input_pane,
            status: if opened.created {
                TerminalTargetStatus::Created
            } else {
                TerminalTargetStatus::Exists
            },
        })
        .into_response(),
        Err(response) => response,
    }
}

/// `DELETE /api/home-terminal?index=N`: end shell N, unless another one has that number by now. Shell 0 is the one the TUI shows, so, like a
/// Session's first paired terminal, it ends only by its own `exit`.
pub async fn close_home_terminal(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TerminalIndexQuery>,
    Json(body): Json<CloseHomeTerminalBody>,
) -> Response {
    // An index out of range is refused like shell 0.
    let index = if query.index == 0 {
        u32::MAX
    } else {
        query.index
    };
    if let Some(response) = refusal(&state, index) {
        return response;
    }
    match tokio::task::spawn_blocking(move || home_terminal::close(index, &body.input_pane)).await {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => {
            tracing::warn!(target: "http.api.sessions", index, "home terminal not closed: {error:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support as support;

    /// Nothing here may start a shell: each request is refused before tmux is asked.
    #[tokio::test]
    #[serial_test::serial]
    async fn read_only_and_cityhall_daemons_offer_no_home_terminal() {
        let _home = crate::session::test_support::isolate_app_dir();
        let body = || {
            let pane = serde_json::json!({
                "identity": {"session_id": "$1", "pane_id": "%1", "pane_pid": 1},
                "server": {"socket": "/s", "pid": 1, "birth": {"boot_id": "b", "start_id": "1"}},
            });
            Json(serde_json::from_value(serde_json::json!({"input_pane": pane})).unwrap())
        };
        let normal = support::build_test_app_state(Vec::new());
        let read_only =
            support::build_test_app_state_configured(Vec::new(), |state| state.read_only = true);
        let cityhall = support::build_test_app_state_cityhall(Vec::new());
        for (state, index, status) in [
            (&read_only, 0, StatusCode::FORBIDDEN),
            (&cityhall, 0, StatusCode::FORBIDDEN),
            (&normal, MAX_TERMINAL_INDEX + 1, StatusCode::BAD_REQUEST),
        ] {
            let query = || Query(TerminalIndexQuery { index });
            let opened = open_home_terminal(State(state.clone()), query(), None).await;
            assert_eq!(opened.status(), status);
            let closed = close_home_terminal(State(state.clone()), query(), body()).await;
            assert_eq!(closed.status(), status);
            // The live socket's handler asks this first.
            assert_eq!(refusal(state, index).map(|r| r.status()), Some(status));
            if index == 0 {
                let listed = list_home_terminals(State(state.clone())).await;
                assert_eq!(listed.status(), status);
            }
        }
        let first = Query(TerminalIndexQuery { index: 0 });
        let closed = close_home_terminal(State(normal), first, body()).await;
        assert_eq!(closed.status(), StatusCode::BAD_REQUEST);
    }
}
