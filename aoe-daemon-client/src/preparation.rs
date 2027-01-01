//! Ephemeral preparation progress. A missing lookup never proves mutation failure.

use std::{future::Future, time::Duration};

use reqwest::{header::HeaderMap, Method, Request, Response};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, MissedTickBehavior};

use crate::{DaemonClientError, RUNTIME_EPOCH_HEADER};

pub const PREPARATION_KEY_HEADER: &str = "AoE-Preparation-Key";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreparationProgress {
    pub epoch: String,
    pub profile: String,
    pub operation: String,
    pub revision: u64,
}

/// Only operations that can own sandbox preparation may extend their wait.
pub fn is_preparation_request(method: &Method, path: &str) -> bool {
    if method != Method::POST {
        return false;
    }
    if matches!(
        path,
        "/api/sessions"
            | "/api/sessions/restart-all"
            | "/api/sessions/import/launch"
            | "/api/sandbox/login"
            | "/api/suggestions/start"
            | "/api/suggestions/start-batch"
            | "/api/acp/quickstart"
    ) {
        return true;
    }
    let Some(tail) = path.strip_prefix("/api/sessions/") else {
        return false;
    };
    let Some((id, operation)) = tail.split_once('/') else {
        return false;
    };
    !id.is_empty()
        && matches!(
            operation,
            "ensure"
                | "start"
                | "restart"
                | "terminal"
                | "container-terminal"
                | "tools/ensure"
                | "recreate-container"
                | "acp/spawn"
                | "acp/restart"
                | "acp/disable"
                | "acp/switch-agent"
                | "acp/switch-provider"
                | "projects"
        )
}

/// Public routing coordinates and daemon-relative identity are not interchangeable.
/// A reverse proxy may mount the daemon below a prefix containing its own `api`.
struct Target {
    operation: String,
    progress_url: reqwest::Url,
}

impl Target {
    fn new(request: &Request, base_path: &str) -> Option<Self> {
        let prefix = base_path;
        let operation = request.url().path().strip_prefix(prefix)?;
        if !is_preparation_request(request.method(), operation) {
            return None;
        }
        let mut progress_url = request.url().clone();
        progress_url.set_path(&format!("{prefix}/api/preparations/"));
        progress_url.set_query(None);
        progress_url.set_fragment(None);
        Some(Self {
            operation: operation.to_owned(),
            progress_url,
        })
    }
}

struct Correlation {
    operation: String,
    epoch: Option<String>,
    profile: Option<String>,
    revision: u64,
}

impl Correlation {
    fn advance(&mut self, progress: PreparationProgress) -> bool {
        if progress.operation != self.operation
            || progress.epoch.is_empty()
            || progress.profile.is_empty()
            || self
                .epoch
                .as_ref()
                .is_some_and(|epoch| *epoch != progress.epoch)
            || self
                .profile
                .as_ref()
                .is_some_and(|profile| *profile != progress.profile)
            || progress.revision <= self.revision
        {
            return false;
        }
        self.epoch = Some(progress.epoch);
        self.profile = Some(progress.profile);
        self.revision = progress.revision;
        true
    }
}

pub(crate) fn matches(request: &Request, base_path: &str) -> bool {
    request
        .url()
        .path()
        .strip_prefix(base_path)
        .is_some_and(|operation| is_preparation_request(request.method(), operation))
}

/// Keep exactly one original request alive while independently observing its lease.
/// `send` is the raw transport, not the preparation-detecting entry point.
pub(crate) async fn execute<F, Fut>(
    mut request: Request,
    base_path: &str,
    window: Duration,
    mut send: F,
) -> Result<Response, DaemonClientError>
where
    F: FnMut(Request, bool) -> Fut,
    Fut: Future<Output = Result<Response, DaemonClientError>>,
{
    let target = Target::new(&request, base_path).expect("classified preparation request");
    let key = request
        .headers()
        .get(PREPARATION_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .unwrap_or_else(uuid::Uuid::new_v4)
        .to_string();
    request.headers_mut().insert(
        reqwest::header::HeaderName::from_bytes(PREPARATION_KEY_HEADER.as_bytes())
            .expect("preparation header name"),
        key.parse().expect("UUID is a header value"),
    );
    // None is unbounded on the raw preparation transport. It must not inherit
    // either a per-request deadline or the HTTP client's default total timeout.
    *request.timeout_mut() = None;
    let mut headers = HeaderMap::new();
    for name in [
        "authorization",
        "cookie",
        "x-aoe-device-binding",
        RUNTIME_EPOCH_HEADER,
    ] {
        for value in request.headers().get_all(name) {
            headers.append(
                reqwest::header::HeaderName::from_bytes(name.as_bytes())
                    .expect("credential header name"),
                value.clone(),
            );
        }
    }
    let mut correlation = Correlation {
        operation: target.operation,
        epoch: request
            .headers()
            .get(RUNTIME_EPOCH_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        profile: request
            .body()
            .and_then(reqwest::Body::as_bytes)
            .and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
            .and_then(|body| {
                body.get("expected_profile")
                    .and_then(serde_json::Value::as_str)
                    .filter(|profile| !profile.is_empty())
                    .map(str::to_owned)
            }),
        revision: 0,
    };
    let mut url = target.progress_url;
    url.path_segments_mut()
        .expect("HTTP URL supports path segments")
        .pop_if_empty()
        .push(&key);
    let original = send(request, true);
    tokio::pin!(original);
    let quiet = tokio::time::sleep(window);
    tokio::pin!(quiet);
    let interval = window / 6;
    let mut ticks = tokio::time::interval_at(Instant::now() + interval, interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            result = &mut original => return result,
            _ = &mut quiet => return Err(DaemonClientError::Timeout),
            _ = ticks.tick() => {}
        }
        let mut lookup = Request::new(Method::GET, url.clone());
        *lookup.headers_mut() = headers.clone();
        *lookup.timeout_mut() = Some(interval.min(crate::DEFAULT_TIMEOUT));
        let progress = async {
            let response = send(lookup, false).await?;
            if !response.status().is_success() {
                return Ok(None);
            }
            crate::decode_json_bounded::<PreparationProgress>(response, crate::MAX_ERROR_BODY_BYTES)
                .await
                .map(Some)
        };
        tokio::pin!(progress);
        tokio::select! {
            biased;
            result = &mut original => return result,
            _ = &mut quiet => return Err(DaemonClientError::Timeout),
            result = &mut progress => {
                if let Ok(Some(progress)) = result {
                    if correlation.advance(progress) {
                        quiet.as_mut().reset(Instant::now() + window);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "preparation_tests.rs"]
mod tests;
