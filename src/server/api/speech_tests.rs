use super::*;
use crate::server::speech::Provider;
use crate::server::test_support::{
    build_router_for_test, build_test_app_state_with_policy,
    build_test_app_state_with_policy_configured, capture_log,
};
use axum::body::Body;
use axum::http::{Method, Request};
use axum::routing::{get, post};
use futures_util::stream::{FuturesUnordered, StreamExt};
use reqwest::dns::Resolve;
use tokio::sync::Semaphore;
use tower::ServiceExt;

const KEY: &str = "speech-test-key";
const AUTHORIZATION: &str = "authorization";

/// A server that wants [`KEY`], lists a language model before its speech model and answers with
/// the form it got.
async fn speech_server() -> String {
    fn signed_in(headers: &HeaderMap) -> bool {
        headers
            .get(AUTHORIZATION)
            .is_some_and(|value| value == format!("Bearer {KEY}").as_str())
    }
    let app = axum::Router::new()
        .route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                if !signed_in(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(json!({ "data": [{ "id": "llama" }, { "id": "qwen3-asr" }] })).into_response()
            }),
        )
        .route(
            "/v1/audio/transcriptions",
            post(|headers: HeaderMap, form: Bytes| async move {
                if !signed_in(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(json!({ "text": String::from_utf8_lossy(&form) })).into_response()
            }),
        );
    serve(app).await
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await });
    address
}

struct Fixture {
    app: axum::Router,
    _home: crate::session::test_support::AppDirGuard,
    temp: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let home = crate::session::test_support::isolate_app_dir_at(temp.path());
    let state =
        build_test_app_state_with_policy(Vec::new(), vec!["localhost".into()], Vec::new(), None);
    Fixture {
        app: build_router_for_test(state),
        _home: home,
        temp,
    }
}

impl Fixture {
    async fn call(
        &self,
        method: Method,
        path: &str,
        hints: &str,
        body: impl Into<Body>,
    ) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(HINTS_HEADER, hints)
            .extension(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::Tcp(([127, 0, 0, 1], 9).into()),
            ))
            .body(body.into())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn connect(&self, body: serde_json::Value) -> (StatusCode, String) {
        self.call(Method::PUT, "/api/speech", "", body.to_string())
            .await
    }
}

#[tokio::test]
async fn a_recording_becomes_text_once_the_server_has_its_key() {
    let server = speech_server().await;
    let fixture = fixture();

    let (status, body) = fixture
        .connect(
            json!({ "provider": "own", "address": format!("{server}/v1/audio/transcriptions/") }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(body.contains("speech_sign_in_refused"), "{body}");

    let (status, body) = fixture
        .connect(json!({
            "provider": "own",
            "address": format!("http://{server}/v1/"),
            "sign_in": { "kind": "key", "key": KEY },
        }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("qwen3-asr") && !body.contains(KEY), "{body}");
    let (_, body) = fixture.call(Method::GET, "/api/speech", "", "").await;
    assert!(
        body.contains("\"signed_in\":true")
            && body.contains("\"live_drafts\":true")
            && !body.contains(KEY),
        "{body}"
    );

    let (status, body) = fixture
        .call(
            Method::POST,
            "/api/speech/transcriptions",
            "Ratatui%0A%3Cworktree%3E",
            "RIFF\0\0\0\0WAVEsound",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The Daemon's common words follow the Client's, without the one it already sent.
    for sent in ["qwen3-asr", "Ratatui, worktree, aoe, rebase", "WAVEsound"] {
        assert!(body.contains(sent), "{sent} is missing in {body}");
    }
}

#[tokio::test]
async fn a_saved_key_stays_with_its_address() {
    let ours = speech_server().await;
    let fixture = fixture();
    let (status, body) = fixture
        .connect(json!({
            "provider": "own",
            "address": format!("http://{ours}"),
            "sign_in": { "kind": "key", "key": KEY },
        }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = crate::session::get_app_dir().unwrap().join("speech.json");
        assert!(file.starts_with(fixture.temp.path()));
        let mode = std::fs::metadata(file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // The same address may change its model without the key being typed again.
    let (status, body) = fixture
        .connect(
            json!({ "provider": "own", "address": format!("http://{ours}"), "model": "other-asr" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A redirect to a server that would accept the key, and a new address, both go without it.
    let target = format!("http://{ours}/v1/models");
    let elsewhere = serve(axum::Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| async move {
            assert!(!headers.contains_key(AUTHORIZATION));
            (StatusCode::TEMPORARY_REDIRECT, [("location", target)])
        }),
    ))
    .await;
    let (status, body) = fixture
        .connect(json!({ "provider": "own", "address": format!("http://{elsewhere}") }))
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(body.contains("speech_failed"), "{body}");
    let (_, body) = fixture.call(Method::GET, "/api/speech", "", "").await;
    assert!(
        body.contains(&ours) && body.contains("other-asr"),
        "a failed attempt replaced the connection: {body}"
    );
}

#[tokio::test]
async fn a_key_never_travels_the_internet_in_the_clear() {
    let fixture = fixture();
    for address in [
        "http://speech.example.com",
        "http://8.8.8.8:8090",
        "http://169.254.169.254",
        "http://user:word@localhost",
        "ftp://localhost",
    ] {
        let (status, body) = fixture
            .connect(json!({ "provider": "own", "address": address }))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{address}: {body}");
        assert!(body.contains("speech_address_refused"), "{address}: {body}");
    }

    // What a private looking name resolves to.
    for (found, kept) in [("8.8.8.8", 0), ("127.0.0.1", 1)] {
        let addresses = speech::PrivateOnly.resolve(found.parse().unwrap()).await;
        assert_eq!(addresses.unwrap().count(), kept, "{found}");
    }
}

/// A server that reports each recording as `arrived` and keeps it until a `release`.
async fn slow_server() -> (Connection, &'static Semaphore, &'static Semaphore) {
    let arrived: &Semaphore = Box::leak(Box::new(Semaphore::new(0)));
    let release: &Semaphore = Box::leak(Box::new(Semaphore::new(0)));
    let models = Json(json!({ "data": [{ "id": "asr" }] }));
    let app = axum::Router::new()
        .route("/v1/models", get(move || async move { models }))
        .route(
            "/v1/audio/transcriptions",
            post(move || async move {
                arrived.add_permits(1);
                release.acquire().await.unwrap().forget();
                Json(json!({ "text": "done" }))
            }),
        );
    let connection = Connection {
        provider: Provider::Own,
        address: format!("http://{}", serve(app).await),
        model: "asr".into(),
        sign_in: SignIn::None,
    };
    (connection, arrived, release)
}

#[tokio::test]
async fn a_recording_begun_with_another_provider_is_not_sent() {
    let server = speech_server().await;
    let fixture = fixture();
    let (status, body) = fixture
        .connect(json!({
            "provider": "own",
            "address": format!("http://{server}/v1/"),
            "sign_in": { "kind": "key", "key": KEY },
        }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let wav = Bytes::from_static(b"RIFF\0\0\0\0WAVEsound");
    for (began, status) in [
        ("own", StatusCode::OK),
        ("elevenlabs", StatusCode::CONFLICT),
    ] {
        let headers = HeaderMap::from_iter([(
            axum::http::HeaderName::from_static(PROVIDER_HEADER),
            began.parse().unwrap(),
        )]);
        let response = transcribe_speech(headers, wav.clone()).await;
        assert_eq!(response.status(), status, "{began}");
    }
}

#[tokio::test]
async fn a_connection_under_test_does_not_undo_a_delete() {
    let (connection, arrived, release) = slow_server().await;
    let fixture = fixture();
    let put = fixture.connect(json!({ "provider": "own", "address": connection.address }));
    let delete = async {
        let _tested = arrived.acquire().await.unwrap();
        let (status, _) = fixture.call(Method::DELETE, "/api/speech", "", "").await;
        release.add_permits(1);
        status
    };
    let both = async { tokio::join!(put, delete) };
    let ((put, body), delete) = tokio::time::timeout(std::time::Duration::from_secs(10), both)
        .await
        .expect("the connection was never tested");
    assert_eq!(delete, StatusCode::NO_CONTENT);
    assert_eq!(put, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("speech_changed"), "{body}");
    assert!(speech::load().unwrap().is_none());
}

#[tokio::test]
async fn a_slow_server_does_not_collect_recordings_without_end() {
    let (connection, _, release) = slow_server().await;
    let fixture = fixture();
    assert!(speech::save(&connection, speech::changes()).unwrap());
    let path = "/api/speech/transcriptions";
    let wav = "RIFF\0\0\0\0WAVEsound";
    let mut calls: FuturesUnordered<_> = (0..7)
        .map(|_| fixture.call(Method::POST, path, "", wav))
        .collect();
    let (status, body) = calls.next().await.unwrap();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(body.contains("speech_busy"), "{body}");
    release.add_permits(6);
    while let Some((status, body)) = calls.next().await {
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

/// Answers with path, headers and form as it got them, or like xAI when the key is wrong.
async fn cloud_server() -> String {
    let app = axum::Router::new().fallback(
        |uri: axum::http::Uri, headers: HeaderMap, form: Bytes| async move {
            let headers = format!("{headers:?}");
            if !headers.contains(KEY) {
                let body = json!({ "error": "Incorrect API key provided." });
                return (StatusCode::BAD_REQUEST, Json(body)).into_response();
            }
            let form = String::from_utf8_lossy(&form).into_owned();
            Json(json!({ "text": format!("{uri} {headers} {form}") })).into_response()
        },
    );
    format!("http://{}", serve(app).await)
}

#[tokio::test]
async fn each_cloud_provider_gets_the_request_it_documents() {
    let _fixture = fixture();
    let address = cloud_server().await;
    let connection = |provider, key: &str| Connection {
        provider,
        address: address.clone(),
        model: "the-model".into(),
        sign_in: SignIn::Key { key: key.into() },
    };
    let hints = ["one two three four five six".to_string()];
    for (provider, wanted) in [
        (
            Provider::Openai,
            [
                "/v1/audio/transcriptions ",
                "\"authorization\"",
                "\"model\"",
                "\"keywords[]\"",
            ],
        ),
        (
            Provider::Elevenlabs,
            [
                "/v1/speech-to-text ",
                "\"xi-api-key\"",
                "\"model_id\"",
                "\"keyterms\"",
            ],
        ),
        (
            Provider::Xai,
            ["/v1/stt ", "\"authorization\"", "\"model\"", "\"keyterm\""],
        ),
    ] {
        let sent = speech::transcribe(&connection(provider, KEY), b"sound".to_vec(), &hints)
            .await
            .unwrap_or_else(|e| panic!("{}", e.message));
        for part in wanted {
            assert!(sent.contains(part), "{part} is missing in {sent}");
        }
        assert!(
            sent.rfind("; name=") == sent.find("; name=\"file\""),
            "{sent}"
        );
        assert_eq!(sent.contains("five six"), provider != Provider::Elevenlabs);
    }
    // Only xAI says with a 400 that the key is wrong.
    for (provider, code) in [
        (Provider::Xai, ApiErrorCode::SpeechSignInRefused),
        (Provider::Own, ApiErrorCode::SpeechFailed),
    ] {
        let refused = speech::transcribe(&connection(provider, "wrong"), vec![], &[]).await;
        assert!(refused.is_err_and(|e| e.code == code));
    }
}

#[tokio::test]
async fn an_answer_that_is_only_the_hints_is_no_text() {
    let _fixture = fixture();
    let hints = speech::clean_hints(&[], "fix(web): the login page");
    let echo = format!("{}.", hints.join(", ").replace("aoe", "AoE"));
    for (answer, wanted) in [
        (echo.as_str(), ""),
        ("Merge the pull request.", "Merge the pull request."),
        ("commit, merge, branch", "commit, merge, branch"),
        ("tmux", "tmux"),
        ("Fix web the login page", "Fix web the login page"),
    ] {
        let body = Json(json!({ "text": answer }));
        let app = axum::Router::new().fallback(move || async move { body });
        let connection = Connection {
            provider: Provider::Own,
            address: format!("http://{}", serve(app).await),
            model: "asr".into(),
            sign_in: SignIn::None,
        };
        let text = speech::transcribe(&connection, b"sound".to_vec(), &hints).await;
        assert!(text.is_ok_and(|text| text == wanted), "{answer}");
    }
}

#[test]
fn every_provider_is_listed() {
    // serde names every variant when it refuses one.
    let refused = serde_json::from_str::<Provider>("\"?\"").err().unwrap();
    let named = refused.to_string().matches('`').count() / 2 - 1;
    assert_eq!(Provider::ALL.len(), named, "{refused}");
}

#[tokio::test]
async fn a_provider_switch_applies_to_the_next_recording_and_my_words_stay_home() {
    let fixture = fixture();
    let ours = speech_server().await;
    let (status, body) = fixture
        .connect(json!({
            "provider": "own",
            "address": format!("http://{ours}"),
            "sign_in": { "kind": "key", "key": KEY },
        }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Not one of the common words, which every provider gets.
    let word = json!({ "word": "kubectl", "heard": ["cube control"] });
    let path = "/api/speech/words";
    let (status, body) = fixture.call(Method::PUT, path, "", word.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let fixture = &fixture;
    // Both servers answer with what they got, so the recording can hold what they heard.
    let sent = || async move {
        let (status, body) = fixture
            .call(
                Method::POST,
                "/api/speech/transcriptions",
                "Ratatui",
                "RIFF\0\0\0\0WAVE cube control",
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
        answer["text"].as_str().unwrap().to_string()
    };
    let text = sent().await;
    assert!(
        text.contains("name=\"prompt\"")
            && text.contains("kubectl, Ratatui, aoe")
            && text.contains("WAVE kubectl"),
        "{text}"
    );

    // A test cannot serve a cloud address, so the switch is saved as `PUT /api/speech` saves it.
    let xai = Connection {
        provider: Provider::Xai,
        address: cloud_server().await,
        model: "the-model".into(),
        sign_in: SignIn::Key { key: KEY.into() },
    };
    assert!(speech::save(&xai, speech::changes()).unwrap());
    let text = sent().await;
    assert!(
        text.starts_with("/v1/stt ")
            && text.contains("name=\"keyterm\"")
            && !text.contains("prompt")
            && !text.contains("kubectl")
            && text.contains("WAVE cube control"),
        "{text}"
    );
}

#[tokio::test]
async fn an_edit_or_undo_keeps_what_another_client_saved_meanwhile() {
    let fixture = fixture();
    let add = json!({ "word": "Ratatui", "heard": ["rat a tooey", "ratty"] });
    // Begun before "ratty" went away and "rata tooy" came.
    let edit = json!({ "word": "ratatui", "heard": ["ratty", "rat a two E", "Rat a tooey"],
        "replaces": "Ratatui", "was": ["rat a tooey", "ratty"] });
    let undo = json!({ "undo": [
        { "from": null, "to": { "word": "Ratatui", "heard": ["Rat a tooey"] } },
        { "from": { "word": "ratatui", "heard": ["rat a tooey"] },
            "to": { "word": "ratatui", "heard": ["rat a tooey", "rat a two e"] } },
    ] });
    let rest = json!({ "word": "ratatui" });
    let meanwhile =
        json!({ "word": "Ratatui", "heard": ["rat a tooey", "rata tooy"], "replaces": "Ratatui" });
    for (method, change, left) in [
        (Method::PUT, add, json!(["rat a tooey", "ratty"])),
        (Method::PUT, meanwhile, json!(["rat a tooey", "rata tooy"])),
        (
            Method::PUT,
            edit,
            json!(["rat a two E", "Rat a tooey", "rata tooy"]),
        ),
        (Method::DELETE, undo, json!(["rata tooy"])),
        (Method::DELETE, rest, json!(null)),
    ] {
        let (status, body) = fixture
            .call(method, "/api/speech/words", "", change.to_string())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(list["words"][0]["heard"], left, "{change}");
    }
}

#[tokio::test]
async fn a_replacement_saved_during_a_recording_counts_for_its_text() {
    let fixture = fixture();
    let app = axum::Router::new().route(
        "/v1/audio/transcriptions",
        post(|_: Bytes| async {
            let word = SaveWord {
                word: "kubectl".into(),
                heard: vec!["cube control".into()],
                replaces: None,
                was: None,
            };
            assert!(words::change(|list| list.set(word)).unwrap().is_ok());
            Json(json!({ "text": "cube control" }))
        }),
    );
    let own = Connection {
        provider: Provider::Own,
        address: format!("http://{}", serve(app).await),
        model: "asr".into(),
        sign_in: SignIn::None,
    };
    assert!(speech::save(&own, speech::changes()).unwrap());
    let path = "/api/speech/transcriptions";
    let (_, body) = fixture
        .call(Method::POST, path, "", "RIFF\0\0\0\0WAVEsound")
        .await;
    assert_eq!(body, r#"{"text":"kubectl"}"#);
}

#[tokio::test]
async fn my_words_and_suggestions_are_not_shown_by_a_read_only_or_a_cityhall_daemon() {
    let mut fixture = fixture();
    let modes: [fn(&mut AppState); 2] = [|s| s.read_only = true, |s| s.cityhall_mode = true];
    for mode in modes {
        fixture.app = build_router_for_test(build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
            mode,
        ));
        for path in ["/api/speech/words", "/api/speech/suggestions"] {
            let (status, body) = fixture.call(Method::GET, path, "", "").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        }
    }
}

#[test]
fn a_fix_is_kept_as_two_texts_a_count_and_a_date_and_only_with_an_own_server() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixture = runtime.block_on(async { fixture() });
    let connect = |provider| {
        let connection = Connection {
            provider,
            address: "http://127.0.0.1:9".into(),
            model: "asr".into(),
            sign_in: SignIn::None,
        };
        assert!(speech::save(&connection, speech::changes()).unwrap());
    };
    let path = "/api/speech/suggestions";
    let file = crate::session::get_app_dir()
        .unwrap()
        .join("speech-fixes.json");
    // A Client that sends more than the two texts must not get the rest stored.
    let fix = json!({ "heard": "crown job", "wanted": "cron job", "message": "Fix the crown job" });
    let send = || {
        let body = json!({ "fixes": [&fix], "message": "Fix the crown job" }).to_string();
        let (status, body) = runtime.block_on(fixture.call(Method::POST, path, "", body));
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    };

    connect(Provider::Xai);
    send();
    assert!(!file.exists(), "a cloud provider is connected");
    connect(Provider::Own);
    let log = capture_log(|| {
        send();
        send();
    });
    assert!(!log.contains("crown") && !log.contains("cron"), "{log}");

    let (_, body) = runtime.block_on(fixture.call(Method::GET, path, "", ""));
    let shown: serde_json::Value = serde_json::from_str(&body).unwrap();
    let waiting = json!([{ "heard": "crown job", "wanted": "cron job", "times": 2 }]);
    assert_eq!(
        shown,
        json!({ "on": true, "waiting": waiting, "dismissed": [] })
    );
    let mut stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert!(stored["fixes"][0]["last"].take().is_u64());
    let kept = json!({
        "heard": "crown job", "wanted": "cron job", "times": 2, "last": null, "dismissed": false,
    });
    assert_eq!(stored, json!({ "fixes": [kept] }));

    let off = json!({ "on": false }).to_string();
    let (_, body) = runtime.block_on(fixture.call(Method::PATCH, path, "", off));
    let shown: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(shown["on"], false);
    let config = crate::session::Config::load().unwrap();
    assert!(!config.speech.suggest_words, "in config.toml");
}

#[tokio::test]
async fn old_fixes_are_forgotten_after_the_own_server_is_gone() {
    let fixture = fixture();
    let cloud = Connection {
        provider: Provider::Xai,
        address: "http://127.0.0.1:9".into(),
        model: "asr".into(),
        sign_in: SignIn::None,
    };
    assert!(speech::save(&cloud, speech::changes()).unwrap());
    let file = crate::session::get_app_dir()
        .unwrap()
        .join("speech-fixes.json");
    let old = json!({ "fixes": [{
        "heard": "crown job", "wanted": "cron job", "times": 2, "last": 0, "dismissed": false,
    }] });
    for (stored, left) in [
        (old.to_string(), Some(json!({ "fixes": [] }))),
        ("damaged".into(), None),
    ] {
        crate::util::secure_store::write_private(&file, stored.as_bytes()).unwrap();
        let (status, body) = fixture.call(Method::GET, "/api/speech", "", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains(r#""suggestions":null"#), "{body}");
        let kept = std::fs::read(&file).unwrap();
        assert_eq!(serde_json::from_slice(&kept).ok(), left, "{stored}");
    }
}

#[test]
fn a_damaged_list_is_named_and_its_words_stay_out_of_the_log() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixture = runtime.block_on(async { fixture() });
    let path = crate::session::get_app_dir()
        .unwrap()
        .join("speech-words.json");
    let damaged = r#"{"words":[{"word":"kubectl","heard":"cube control","used":0}]}"#;
    crate::util::secure_store::write_private(&path, damaged.as_bytes()).unwrap();
    let mut answer = None;
    let log = capture_log(|| {
        let paths = ["/api/speech/words", "/api/speech/suggestions"];
        answer = Some(paths.map(|path| runtime.block_on(fixture.call(Method::GET, path, "", ""))));
    });
    let answers = answer.unwrap();
    for (status, body) in &answers {
        assert_eq!(*status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    }
    for text in [&log, &answers[0].1, &answers[1].1] {
        assert!(
            text.contains("speech-words.json") && !text.contains("cube control"),
            "{text}"
        );
    }
}
