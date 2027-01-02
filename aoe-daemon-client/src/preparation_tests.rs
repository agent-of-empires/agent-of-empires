use super::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const WINDOW: Duration = Duration::from_millis(60);

#[derive(Clone, Copy)]
enum Progress {
    Advancing,
    Missing,
    Malformed,
    Unrelated,
    WrongEpoch,
    WrongProfile,
    Stalled,
    EpochChanged,
    ProfileChanged,
    SlowLookup,
}

fn response(status: u16, body: impl Into<String>) -> Response {
    hyper::Response::builder()
        .status(status)
        .body(body.into())
        .unwrap()
        .into()
}

async fn run(
    mode: Progress,
    initial_error: bool,
) -> (Result<Response, DaemonClientError>, Duration, usize) {
    run_for(mode, initial_error, "", "/api/sessions/session/ensure").await
}

async fn run_for(
    mode: Progress,
    initial_error: bool,
    base_path: &str,
    operation: &str,
) -> (Result<Response, DaemonClientError>, Duration, usize) {
    let prefix = base_path;
    let posts = Rc::new(Cell::new(0));
    let polls = Rc::new(Cell::new(0));
    let key = Rc::new(RefCell::new(String::new()));
    let requested_identity = !matches!(mode, Progress::EpochChanged | Progress::ProfileChanged);
    let mut request = reqwest::Client::new()
        .post(format!("http://localhost{prefix}{operation}?index=2"))
        .header("authorization", "Bearer test")
        .header("cookie", "aoe_session=test")
        .header("x-aoe-device-binding", "binding")
        .timeout(Duration::from_millis(1));
    if requested_identity {
        request = request
            .header(RUNTIME_EPOCH_HEADER, "epoch-1")
            .json(&serde_json::json!({"expected_profile": "work"}));
    }
    let supplied_key = "a8098c1a-f86e-11da-bd1a-00112444be1e";
    if matches!(mode, Progress::Stalled) {
        request = request.header(PREPARATION_KEY_HEADER, supplied_key);
    }
    let request = request.build().unwrap();
    let started = Instant::now();
    let result = execute(request, base_path, WINDOW, {
        let posts = posts.clone();
        move |request, preparing| {
            let posts = posts.clone();
            let polls = polls.clone();
            let key = key.clone();
            async move {
                assert_eq!(request.headers()["authorization"], "Bearer test");
                assert_eq!(request.headers()["cookie"], "aoe_session=test");
                assert_eq!(request.headers()["x-aoe-device-binding"], "binding");
                assert_eq!(
                    request
                        .headers()
                        .get(RUNTIME_EPOCH_HEADER)
                        .map(|value| value.to_str().unwrap()),
                    requested_identity.then_some("epoch-1"),
                );
                if preparing {
                    posts.set(posts.get() + 1);
                    assert_eq!(request.method(), Method::POST);
                    assert_eq!(request.url().path(), format!("{prefix}{operation}"));
                    assert_eq!(request.url().query(), Some("index=2"));
                    assert!(request.timeout().is_none());
                    *key.borrow_mut() = request.headers()[PREPARATION_KEY_HEADER]
                        .to_str()
                        .unwrap()
                        .to_owned();
                    assert!(uuid::Uuid::parse_str(&key.borrow()).is_ok());
                    if matches!(mode, Progress::Stalled) {
                        assert_eq!(*key.borrow(), supplied_key);
                    }
                    tokio::time::sleep(if initial_error {
                        Duration::from_millis(11)
                    } else {
                        WINDOW * 3
                    })
                    .await;
                    return Ok(response(
                        if initial_error { 409 } else { 201 },
                        "original body",
                    ));
                }
                assert_eq!(request.method(), Method::GET);
                assert_eq!(
                    request.url().path(),
                    format!("{prefix}/api/preparations/{}", key.borrow())
                );
                assert!(request.url().query().is_none());
                assert_eq!(request.timeout(), Some(&(WINDOW / 6)));
                polls.set(polls.get() + 1);
                let revision = polls.get() as u64;
                if matches!(mode, Progress::SlowLookup) {
                    return std::future::pending().await;
                }
                if matches!(mode, Progress::Missing) {
                    return Ok(response(404, "not found"));
                }
                if matches!(mode, Progress::Malformed) {
                    return Ok(response(200, "not JSON"));
                }
                let progress = PreparationProgress {
                    operation: if matches!(mode, Progress::Unrelated) {
                        "/api/sessions/another/ensure".into()
                    } else {
                        operation.into()
                    },
                    epoch: if matches!(mode, Progress::WrongEpoch)
                        || (revision > 1 && matches!(mode, Progress::EpochChanged))
                    {
                        "epoch-2".into()
                    } else {
                        "epoch-1".into()
                    },
                    profile: if matches!(mode, Progress::WrongProfile)
                        || (revision > 1 && matches!(mode, Progress::ProfileChanged))
                    {
                        "another-profile".into()
                    } else {
                        "work".into()
                    },
                    revision: if matches!(mode, Progress::Stalled) {
                        1
                    } else {
                        revision
                    },
                };
                Ok(response(200, serde_json::to_string(&progress).unwrap()))
            }
        }
    })
    .await;
    (result, started.elapsed(), posts.get())
}

#[tokio::test(start_paused = true)]
async fn preparation_quiet_window_advancing_heartbeats_keep_exactly_one_post_alive() {
    let (result, elapsed, posts) = run(Progress::Advancing, false).await;
    assert_eq!(posts, 1);
    assert_eq!(elapsed, WINDOW * 3);
    let response = result.unwrap();
    assert_eq!(response.status(), 201);
    assert_eq!(crate::decode_text(response).await.unwrap(), "original body");
}

#[tokio::test(start_paused = true)]
async fn preparation_quiet_window_missing_unrelated_and_wrong_epoch_do_not_renew() {
    for progress in [
        Progress::Missing,
        Progress::Malformed,
        Progress::Unrelated,
        Progress::WrongEpoch,
        Progress::WrongProfile,
        Progress::SlowLookup,
    ] {
        let (result, elapsed, posts) = run(progress, false).await;
        assert!(matches!(result, Err(DaemonClientError::Timeout)));
        assert_eq!(elapsed, WINDOW);
        assert_eq!(posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn preparation_quiet_window_stalled_revision_and_changed_identity_do_not_renew() {
    for progress in [
        Progress::Stalled,
        Progress::EpochChanged,
        Progress::ProfileChanged,
    ] {
        let (result, elapsed, posts) = run(progress, false).await;
        assert!(matches!(result, Err(DaemonClientError::Timeout)));
        assert_eq!(elapsed, WINDOW + WINDOW / 6);
        assert_eq!(posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn preparation_quiet_window_preserves_original_error_during_stalled_lookup() {
    let (result, elapsed, posts) = run(Progress::SlowLookup, true).await;
    let response = result.unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(crate::decode_text(response).await.unwrap(), "original body");
    assert_eq!(elapsed, Duration::from_millis(11));
    assert_eq!(posts, 1);
}

#[tokio::test(start_paused = true)]
async fn preparation_quiet_window_prefix_and_switch_identity_remain_daemon_relative() {
    for prefix in ["", "/aoe", "/aoe/", "/aoe//", "/proxy/api/aoe/api"] {
        for operation in [
            "/api/sessions/session/ensure",
            "/api/sessions/session/acp/switch-agent",
            "/api/sessions/session/acp/switch-provider",
        ] {
            let (result, elapsed, posts) =
                run_for(Progress::Advancing, false, prefix, operation).await;
            assert_eq!(result.unwrap().status(), 201, "{prefix}{operation}");
            assert_eq!(elapsed, WINDOW * 3);
            assert_eq!(posts, 1);
            for progress in [Progress::Stalled, Progress::Unrelated, Progress::WrongEpoch] {
                let (result, elapsed, posts) = run_for(progress, false, prefix, operation).await;
                assert!(matches!(result, Err(DaemonClientError::Timeout)));
                assert!(elapsed <= WINDOW + WINDOW / 6);
                assert_eq!(posts, 1);
            }
        }
    }
}

#[test]
fn preparation_quiet_window_requires_the_exact_configured_prefix() {
    let http = reqwest::Client::new();
    for (prefix, path) in [
        ("/aoe", "/aoe-extra/api/sessions/session/ensure"),
        ("/aoe", "/api/sessions/session/ensure"),
        ("/proxy/api/aoe/api", "/proxy/api/sessions/session/ensure"),
        (
            "/proxy/api/aoe/api",
            "/proxy/api/aoe/api-extra/api/sessions/session/ensure",
        ),
    ] {
        let request = http
            .post(format!("http://localhost{path}"))
            .build()
            .unwrap();
        assert!(!matches(&request, prefix), "{prefix}: {path}");
    }
}

#[test]
fn preparation_quiet_window_never_tracks_observers_or_unrelated_mutations() {
    for path in [
        "/api/preparations/key",
        "/api/runtime",
        "/api/sessions/session/stop",
        "/api/sessions/session/acp/enable",
        "/api/sessions/session/creation/cancel",
        "/api/sessions/creation-trust",
        "/api/suggestions/refresh",
        "/api/sandbox/login/id/code",
    ] {
        assert!(!is_preparation_request(&Method::POST, path), "{path}");
    }
    assert!(!is_preparation_request(&Method::GET, "/api/sessions"));
    assert!(!is_preparation_request(
        &Method::GET,
        "/api/sessions/session/acp/disable"
    ));
}
