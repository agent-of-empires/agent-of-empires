#![cfg(unix)]
mod config_options {
    use crate::acp::state::Event;
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn pending_config_and_mode_hold_fresh_until_native_result_is_applied() {
        use crate::acp::acp_client::test_helpers::SdkTestOptions;
        use crate::acp::establishment::{
            AcpEstablishment, EstablishmentOrigin, EstablishmentTarget,
        };
        use crate::server::managed::with_managed;
        use serde_json::json;
        use std::future::Future;
        use std::time::Duration;
        use tokio::sync::oneshot;

        async fn bounded<T>(future: impl Future<Output = T>) -> T {
            tokio::time::timeout(Duration::from_secs(15), future)
                .await
                .expect("actual managed config/Fresh boundary")
        }

        fn durable_row(id: &str) -> crate::session::Instance {
            crate::session::Storage::open_unwatched("test")
                .unwrap()
                .load_instances_complete()
                .unwrap()
                .into_iter()
                .find(|row| row.id == id)
                .expect("genuine managed row")
        }

        with_managed(|scope| {
            Box::pin(async move {
                for case in ["config", "mode-config", "mode-legacy"] {
                    let directory = scope.tempdir();
                    let (write_pending, writing) = oneshot::channel();
                    scope.configure_sdk(SdkTestOptions {
                        fresh_write_pending: Some(write_pending),
                        ..Default::default()
                    });
                    let option = |value: &str| {
                        let mut option = json!({
                            "id":"test-option", "name":"Test option", "type":"select",
                            "currentValue":value,
                            "options":[{"value":"old","name":"Old"},{"value":"new","name":"New"}]
                        });
                        if case == "mode-config" {
                            option["category"] = json!("mode");
                        }
                        option
                    };
                    let initial_option = option("old");
                    let applied_option = option("new");
                    let (setter_seen, setter_received) = oneshot::channel();
                    let (fresh_seen, fresh_received) = oneshot::channel();
                    let (mut setter_seen, mut fresh_seen) = (Some(setter_seen), Some(fresh_seen));
                    let mut news = 0;
                    let (config, native) = scope.native_peer(
                        directory.path().into(),
                        "codex",
                        "codex",
                        move |request| {
                            let id = request.get("id")?;
                            match request["method"].as_str().unwrap() {
                                "initialize" => Some(json!({"jsonrpc":"2.0","id":id,"result":{
                                    "protocolVersion":1,"agentCapabilities":{}
                                }})),
                                "session/new" => {
                                    news += 1;
                                    match news {
                                        1 => {
                                            let mut result = json!({"sessionId":"config-old"});
                                            if case == "mode-legacy" {
                                                result["modes"] = json!({
                                                    "currentModeId":"old",
                                                    "availableModes":[
                                                        {"id":"old","name":"Old"},
                                                        {"id":"new","name":"New"}
                                                    ]
                                                });
                                            } else {
                                                result["configOptions"] = json!([initial_option]);
                                            }
                                            Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
                                        }
                                        2 => {
                                            fresh_seen.take().unwrap().send(id.clone()).unwrap();
                                            None
                                        }
                                        _ => panic!("Fresh cannot issue another Native New"),
                                    }
                                }
                                "session/set_config_option" | "session/set_mode" => {
                                    let expected = if case == "mode-legacy" {
                                        "session/set_mode"
                                    } else {
                                        "session/set_config_option"
                                    };
                                    assert_eq!(request["method"], expected);
                                    assert_eq!(request["params"]["sessionId"], "config-old");
                                    setter_seen.take().unwrap().send(id.clone()).unwrap();
                                    None
                                }
                                other => panic!("unexpected Native operation: {other}"),
                            }
                        },
                    );
                    let mut client = scope.spawn(config, case).await.unwrap();
                    bounded(client.ready()).await;
                    let actual = client.actual();
                    let owner = actual.connected_runner().unwrap();
                    let original = actual
                        .establishment_projection()
                        .unwrap()
                        .receipt_snapshot()
                        .unwrap();
                    let predecessor = durable_row(&client.id).acp_establishment;
                    if case == "config" {
                        client
                            .set_config_option("test-option", "new", false, None)
                            .await
                            .unwrap();
                    } else {
                        client.set_mode("new", None).await.unwrap();
                    }
                    let setter_id = bounded(setter_received).await.unwrap();
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                    let proposal = client.prepare_reset(deadline).await;
                    let (reset_completed, reset_result) = oneshot::channel();
                    let reset = scope.spawn_helper(async move {
                        let result = actual
                            .reset_session("clear", proposal, deadline, deadline)
                            .await;
                        reset_completed
                            .send(result)
                            .expect("reset result receiver must remain live");
                    });
                    // This signal comes from the actual writer's first Pending poll.
                    // The peer still owns the unanswered setter on this same runner.
                    bounded(writing).await.unwrap();
                    assert_eq!(durable_row(&client.id).acp_establishment, predecessor);
                    assert_eq!(client.actual().connected_runner(), Some(owner));
                    assert_eq!(
                        native
                            .requests()
                            .iter()
                            .filter(|method| *method == "session/new")
                            .count(),
                        1
                    );

                    let result = if case == "mode-legacy" {
                        json!({})
                    } else {
                        json!({"configOptions":[applied_option]})
                    };
                    native
                        .send(json!({"jsonrpc":"2.0","id":setter_id,"result":result}))
                        .await;
                    bounded(async {
                        loop {
                            match client
                                .next_event()
                                .await
                                .expect("actual managed publication")
                            {
                                Event::ConfigOptionsUpdated { options }
                                    if case == "config"
                                        && options.iter().any(|option| {
                                            option.id == "test-option"
                                                && option.current_value == "new"
                                        }) =>
                                {
                                    break
                                }
                                Event::CurrentModeChanged { current_mode_id }
                                    if case != "config" && current_mode_id == "new" =>
                                {
                                    break
                                }
                                Event::ConfigOptionSwitchFailed { reason, .. }
                                | Event::ModeSwitchFailed { reason, .. } => panic!("{reason}"),
                                Event::AcpConnectionUnavailable { .. } => {
                                    panic!("original physical Native owner must remain live")
                                }
                                Event::AgentStartupError { message, .. } => panic!("{message}"),
                                _ => {}
                            }
                        }
                    })
                    .await;
                    // Fresh may issue now, but cannot replace the snapshot until its
                    // actual Native response below. Inspect the applied setter first.
                    let fresh_id = bounded(fresh_received).await.unwrap();
                    let snapshot = client
                        .app_state()
                        .session_service
                        .fold_control_state(&client.id)
                        .await
                        .unwrap();
                    if case == "config" {
                        assert!(snapshot
                            .config_options
                            .iter()
                            .any(|option| option.id == "test-option"
                                && option.current_value == "new"));
                    } else {
                        assert_eq!(snapshot.current_mode_id.as_deref(), Some("new"));
                    }
                    native
                        .send(json!({"jsonrpc":"2.0","id":fresh_id,
                    "result":{"sessionId":"config-fresh"}}))
                        .await;
                    assert!(matches!(bounded(reset_result).await.unwrap().unwrap(),
                    crate::acp::acp_client::ResetSessionOutcome::Reset { new_acp_session_id }
                        if new_acp_session_id == "config-fresh"));
                    bounded(reset).await.unwrap();
                    bounded(client.ready()).await;
                    let row = durable_row(&client.id);
                    let receipt = client
                        .actual()
                        .establishment_projection()
                        .unwrap()
                        .receipt_snapshot()
                        .unwrap();
                    assert_eq!(client.actual().connected_runner(), Some(owner));
                    assert_eq!(receipt.owner, owner);
                    assert_ne!(receipt.attempt.id, original.attempt.id);
                    assert_eq!(receipt.attempt.origin, EstablishmentOrigin::LiveFresh);
                    assert_eq!(receipt.attempt.target, EstablishmentTarget::New);
                    assert_eq!(row.acp_session_id.as_deref(), Some("config-fresh"));
                    assert!(matches!(row.acp_establishment,
                    Some(AcpEstablishment::Applied { attempt_id })
                        if attempt_id == receipt.attempt.id));
                    let setter = if case == "mode-legacy" {
                        "session/set_mode"
                    } else {
                        "session/set_config_option"
                    };
                    assert_eq!(
                        native.requests(),
                        ["initialize", "session/new", setter, "session/new"]
                    );
                    client.shutdown().await.unwrap();
                }
            })
        })
        .await;
    }
}
mod permission_handlers {
    use crate::acp::approvals::{ApprovalDecision, Nonce};
    use crate::acp::state::Event;
    use agent_client_protocol::v1::schema::CreateElicitationRequest;
    use std::sync::Arc;
    use tokio::sync::oneshot;
    #[tokio::test]
    #[serial_test::serial]
    async fn managed_native_unpublished_decisions_refuse_without_user_outcomes() {
        use crate::server::managed::{with_managed, ManagedClient};
        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::Json;
        use serde_json::json;
        use std::time::Duration;

        struct PublicationFault {
            state: Arc<crate::server::AppState>,
            id: String,
            status: Option<crate::session::Status>,
            sqlite: bool,
        }

        impl PublicationFault {
            fn restore(&mut self) -> anyhow::Result<()> {
                if let Some(status) = self.status {
                    crate::session::Storage::open_unwatched("test")?.update(|rows, _| {
                        let row = rows
                            .iter_mut()
                            .find(|row| row.id == self.id)
                            .ok_or(crate::session::SessionGone)?;
                        anyhow::ensure!(
                            row.status == crate::session::Status::Stopped || row.status == status,
                            crate::session::LifecycleReservationError::Superseded
                        );
                        row.status = status;
                        Ok(())
                    })?;
                    self.status = None;
                }
                if self.sqlite {
                    self.state
                        .acp_event_store
                        .test_conn()
                        .execute_batch("DROP TRIGGER IF EXISTS reject_pending_request;")?;
                    self.sqlite = false;
                }
                Ok(())
            }
        }

        impl Drop for PublicationFault {
            fn drop(&mut self) {
                if let Err(error) = self.restore() {
                    eprintln!("owned publication fault restoration failed: {error}");
                }
            }
        }

        async fn assert_unresolvable(client: &ManagedClient, nonce: &Nonce, question: bool) {
            let state = State(client.app_state());
            let path = Path((client.id.clone(), nonce.0.clone()));
            let response = if question {
                crate::server::api::resolve_elicitation(
                    state,
                    path,
                    None,
                    None,
                    Ok(Json(
                        serde_json::from_value(json!({
                            "action": "accept", "answers": {"name": "Not published"}
                        }))
                        .unwrap(),
                    )),
                )
                .await
                .into_response()
            } else {
                crate::server::api::resolve_approval(
                    state,
                    path,
                    Ok(Json(
                        serde_json::from_value(json!({"decision": "Allow"})).unwrap(),
                    )),
                )
                .await
                .into_response()
            };
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }

        with_managed(|scope| Box::pin(async move {
            for original in [true, false] {
                for question in [false, true] {
                    for discard in [false, true] {
                        let phase = std::cell::Cell::new("creating original");
                        tokio::time::timeout(Duration::from_secs(30), async {
                            let directory = scope.tempdir();
                            let sid = uuid::Uuid::new_v4().to_string();
                            let callback_id = format!("callback-{sid}");
                            let (constructor_tx, constructor_rx) = oneshot::channel();
                            let (prompt_tx, prompt_rx) = oneshot::channel();
                            let mut constructor_tx = Some(constructor_tx);
                            let mut prompt_tx = Some(prompt_tx);
                            let (config, mut native) = scope.native_peer(
                                directory.path().into(), "codex", "codex", move |request| {
                                    let id = request.get("id")?;
                                    match request["method"].as_str().unwrap() {
                                        "initialize" => Some(json!({"jsonrpc":"2.0","id":id,
                                            "result":{"protocolVersion":1,"agentCapabilities":{}}})),
                                        "session/new" => {
                                            constructor_tx.take().unwrap().send(id.clone()).unwrap();
                                            None
                                        }
                                        "session/prompt" => {
                                            prompt_tx.take().unwrap().send(id.clone()).unwrap();
                                            None
                                        }
                                        "session/cancel" => None,
                                        other => panic!("unexpected Native operation: {other}"),
                                    }
                                },
                            );
                            let mut client = scope.spawn(config, "unpublished-decision").await.unwrap();
                            let constructor_id = constructor_rx.await.unwrap();
                            let state = client.app_state();
                            let mut prompt_id = None;
                            if !original {
                                native.send(json!({"jsonrpc":"2.0","id":constructor_id,
                                    "result":{"sessionId":sid}})).await;
                                client.ready().await;
                                phase.set("awaiting creation finalization");
                                let storage = crate::session::Storage::open_unwatched("test").unwrap();
                                loop {
                                    let row = storage.load_instances_complete().unwrap().into_iter()
                                        .find(|row| row.id == client.id).unwrap();
                                    if row.status == crate::session::Status::Idle {
                                        drop(state.session_service.prompt_submission(&client.id).await);
                                        break;
                                    }
                                    tokio::task::yield_now().await;
                                }
                                client.send_prompt("one explicit prompt", &[]).await.unwrap();
                                prompt_id = Some(prompt_rx.await.unwrap());
                            }
                            let actual = client.actual();
                            let owner = actual.connected_runner().unwrap();
                            let pause = client.pause_drain().await;
                            let prefix = state.acp_event_store.highest_seq(&client.id).unwrap();
                            let params = if question {
                                serde_json::to_value(CreateElicitationRequest::new(
                                    agent_client_protocol::v1::schema::ElicitationFormMode::new(
                                        agent_client_protocol::v1::schema::ElicitationSessionScope::new(sid.clone()),
                                        agent_client_protocol::v1::schema::ElicitationSchema::new().string("name", true),
                                    ),
                                    "A question the host cannot publish",
                                )).unwrap()
                            } else {
                                json!({"sessionId":sid,
                                    "toolCall":{"toolCallId":"unpublished-tool","title":"Unpublished tool"},
                                    "options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]})
                            };
                            native.send(json!({"jsonrpc":"2.0","id":callback_id,
                                "method":if question { "elicitation/create" } else { "session/request_permission" },
                                "params":params})).await;
                            // The real handler parked its real responder before the drain's dequeue.
                            let (nonce, publication) = loop {
                                let pending = actual.test_pending_responders();
                                let responders = pending.lock().await;
                                if let Some((nonce, responder)) = responders.iter().next() {
                                    break (nonce.clone(), responder.publication.clone().unwrap());
                                }
                                drop(responders);
                                tokio::task::yield_now().await;
                            };
                            assert_eq!(publication.is_original(), original);
                            assert!(!publication.published_at(u64::MAX));
                            assert_unresolvable(&client, &nonce, question).await;
                            let storage = crate::session::Storage::open_unwatched("test").unwrap();
                            let status = storage.load_instances_complete().unwrap().into_iter()
                                .find(|row| row.id == client.id).unwrap().status;
                            let mut fault = PublicationFault {
                                state: Arc::clone(&state),
                                id: client.id.clone(),
                                status: discard.then_some(status),
                                sqlite: !discard,
                            };
                            if discard {
                                storage.update(|rows, _| {
                                    rows.iter_mut().find(|row| row.id == client.id).unwrap().status = crate::session::Status::Stopped;
                                    Ok(())
                                }).unwrap();
                            } else {
                                // Use the existing SQLite fault seam, not a sink that pretends to fail.
                                state.acp_event_store.test_conn().execute_batch(
                                    "CREATE TEMP TRIGGER reject_pending_request BEFORE INSERT ON acp_events
                                     WHEN NEW.discriminant IN ('ApprovalRequested','ElicitationRequested')
                                     BEGIN SELECT RAISE(ABORT,'pending request append fault'); END;"
                                ).unwrap();
                            }
                            drop(pause);
                            phase.set("awaiting host refusal");
                            let refused = native.reply().await;
                            assert_eq!(refused["id"], callback_id, "{refused}");
                            assert_eq!(refused["error"]["code"], -32603, "{refused}");
                            assert!(refused.get("result").is_none(), "host refusal is not a user decision: {refused}");
                            assert!(actual.test_pending_responders().lock().await.is_empty());
                            assert!(!publication.published_at(u64::MAX));
                            assert_eq!(actual.connected_runner(), Some(owner));
                            assert_unresolvable(&client, &nonce, question).await;
                            if !discard {
                                phase.set("awaiting append failure notice");
                                loop {
                                    match client.next_event().await.expect("public append failure") {
                                        Event::SessionNotice { severity, .. } if severity == "error" => {
                                            break;
                                        }
                                        Event::ApprovalRequested { .. } | Event::ElicitationRequested { .. } =>
                                            panic!("unpublished request must not grant a UI capability"),
                                        _ => {}
                                    }
                                }
                            }
                            phase.set("restoring owned publication fault");
                            fault.restore().unwrap();
                            let reduced = state.session_service.fold_control_state(&client.id).await.unwrap();
                            assert!(reduced.pending_approvals.is_empty());
                            assert!(reduced.pending_elicitations.is_empty());
                            assert!(reduced.original_decision_nonces.is_empty());
                            let suffix = state.acp_event_store.replay_from(&client.id, prefix).unwrap();
                            assert!(!suffix.iter().any(|stored| matches!(stored.event.as_ref(),
                                Event::ApprovalRequested { .. } | Event::ElicitationRequested { .. }
                                | Event::ApprovalResolved { .. } | Event::ElicitationResolved { .. }
                                | Event::SessionContextReset { .. })));
                            assert!(state.acp_supervisor.take_startup_requeues().is_empty());
                            if original {
                                phase.set("settling original result");
                                assert!(!reduced.connection_ready);
                                assert_eq!(native.requests(), ["initialize", "session/new"]);
                                native.send(json!({"jsonrpc":"2.0","id":constructor_id,
                                    "result":{"sessionId":sid}})).await;
                                let ready = state.acp_supervisor.wait_until_ready(&client.id).await;
                                assert!(matches!(ready,
                                    Err(crate::acp::supervisor::SupervisorError::Establishment(
                                        crate::acp::establishment::EstablishmentRefusal::Unconfirmed
                                            | crate::acp::establishment::EstablishmentRefusal::Superseded
                                    ))
                                ), "an uncertified Original prefix cannot grant readiness");
                                assert!(actual.establishment_projection().unwrap().applied().is_none());
                            } else {
                                assert_eq!(native.requests(), ["initialize", "session/new", "session/prompt"]);
                                if !discard {
                                    native.send(json!({"jsonrpc":"2.0","id":prompt_id.unwrap(),
                                        "result":{"stopReason":"end_turn"}})).await;
                                    while !matches!(client.next_event().await.expect("genuine prompt completion"), Event::Stopped { .. }) {}
                                }
                            }
                            phase.set("retiring captured original");
                            client.shutdown().await.unwrap();
                        }).await.unwrap_or_else(|_| panic!(
                            "unpublished Native callback deadline: original={original}, question={question}, discard={discard}, phase={}",
                            phase.get(),
                        ));
                    }
                }
            }
        })).await;
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn managed_native_original_decisions_do_not_grant_current_and_current_resolves_through_http(
    ) {
        use crate::server::managed::with_managed;
        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::Json;
        use serde_json::json;
        use std::time::Duration;

        with_managed(|scope| {
            Box::pin(async move {
                for target in ["load", "new"] {
                let mut stage = "Native constructor request";
                // Keep the managed lifecycle case out of Timeout's inline future.
                let observed = tokio::time::timeout(Duration::from_secs(30), Box::pin(async {
                    let directory = scope.tempdir();
                    let original_file = directory.path().join("constructor-original.txt");
                    std::fs::write(&original_file, "Original constructor I/O").unwrap();
                    let original_id = if target == "load" {
                        let (config, original_native) = scope.native_peer(
                            directory.path().into(),
                            "codex",
                            "codex",
                            |request| {
                                let id = request.get("id")?;
                                Some(match request["method"].as_str().unwrap() {
                                    "initialize" => json!({"jsonrpc":"2.0","id":id,
                                        "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}),
                                    "session/new" => json!({"jsonrpc":"2.0","id":id,
                                        "result":{"sessionId":"elicitation-native"}}),
                                    method => panic!("unexpected priming Native request: {method}"),
                                })
                            },
                        );
                        let original = Box::pin(scope.spawn(config, "elicitation-prime")).await.unwrap();
                        original.ready().await;
                        let id = original.id.clone();
                        Box::pin(original.stop_session()).await;
                        assert_eq!(original_native.requests(), ["initialize", "session/new"]);
                        Some(id)
                    } else {
                        None
                    };
                    let constructor_method = if target == "load" {
                        "session/load"
                    } else {
                        "session/new"
                    };
                    let (new_seen, new_received) = oneshot::channel();
                    let (prompt_seen, prompt_received) = oneshot::channel();
                    let mut new_seen = Some(new_seen);
                    let mut prompt_seen = Some(prompt_seen);
                    let (config, mut native) = scope.native_peer(
                        directory.path().into(),
                        "codex",
                        "codex",
                        move |request| {
                            let id = request.get("id")?;
                            match request["method"].as_str().unwrap() {
                                "initialize" => Some(json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}
                                })),
                                method if method == constructor_method => {
                                    new_seen.take().unwrap().send(id.clone()).unwrap();
                                    None
                                }
                                "session/prompt" => {
                                    prompt_seen.take().unwrap().send(id.clone()).unwrap();
                                    None
                                }
                                other => panic!("unexpected managed native operation: {other}"),
                            }
                        },
                    );
                    let mut client = match original_id {
                        Some(id) => Box::pin(scope.resume_stopped(&id, config)).await,
                        None => Box::pin(scope.spawn(config, "native-elicitation")).await.unwrap(),
                    };
                    let constructor_id = new_received.await.unwrap();
                    stage = "Original constructor I/O";
                    native
                        .send(json!({
                            "jsonrpc": "2.0", "id": "pending-original-read",
                            "method": "fs/read_text_file",
                            "params": {"sessionId": "elicitation-native", "path": original_file}
                        }))
                        .await;
                    let original_read = native.reply().await;
                    assert_eq!(original_read["id"], "pending-original-read");
                    assert_eq!(original_read["result"]["content"], "Original constructor I/O", "{original_read}");
                    stage = "Original decisions without Current authority";
                    let state = client.app_state();
                    assert!(!state.session_service.fold_control_state(&client.id).await.unwrap().connection_ready);
                    assert!(client.send_prompt("must not become a Current prompt", &[]).await.is_err());
                    let question = CreateElicitationRequest::new(
                        agent_client_protocol::v1::schema::ElicitationFormMode::new(
                            agent_client_protocol::v1::schema::ElicitationSessionScope::new(
                                "elicitation-native",
                            ),
                            agent_client_protocol::v1::schema::ElicitationSchema::new()
                                .string("name", true),
                        ),
                        "Please enter your name",
                    );
                    let callback_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let callback_url = format!("http://{}/callback?state=synthetic&code=synthetic",
                        callback_listener.local_addr().unwrap());
                    let mut authorization = reqwest::Url::parse("https://identity.example/authorize").unwrap();
                    authorization.query_pairs_mut()
                        .append_pair("redirect_uri", &format!("http://{}/callback", callback_listener.local_addr().unwrap()))
                        .append_pair("state", "synthetic");
                    let url_question = CreateElicitationRequest::new(
                        agent_client_protocol::v1::schema::ElicitationUrlMode::new(
                            agent_client_protocol::v1::schema::ElicitationSessionScope::new("elicitation-native"),
                            "synthetic-sign-in", authorization.as_str(),
                        ), "Sign in");
                    for (request_id, method, params) in [
                        ("pending-permission", "session/request_permission", json!({
                            "sessionId": "elicitation-native",
                            "toolCall": {"toolCallId": "pending-tool", "title": "Pending tool"},
                            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]
                        })),
                        ("pending-question", "elicitation/create", serde_json::to_value(&question).unwrap()),
                        ("pending-url", "elicitation/create", serde_json::to_value(&url_question).unwrap()),
                    ] {
                        native
                            .send(json!({
                                "jsonrpc": "2.0", "id": request_id,
                                "method": method, "params": params
                            }))
                            .await;
                        let nonce = loop {
                            tokio::select! {
                                response = native.reply() => panic!("Original question returned before a human answer: {response}"),
                                event = client.next_event() => match event.expect("pending constructor publication") {
                                    Event::ApprovalRequested { approval } => {
                                        assert_eq!(request_id, "pending-permission");
                                        break approval.nonce;
                                    }
                                    Event::ElicitationRequested { elicitation } => {
                                        assert!(matches!(request_id, "pending-question" | "pending-url"));
                                        break elicitation.nonce;
                                    }
                                    Event::AcpConnectionUnavailable { .. } => panic!("original Native must remain connected"),
                                    _ => {}
                                }
                            }
                        };
                        let publication = client.actual().test_pending_responders().lock().await
                            .get(&nonce).unwrap().publication.clone().expect("actual Native request custody");
                        assert!(publication.is_original());
                        assert_eq!(publication.metadata().scope, crate::acp::event_sender::EventScope::HistoryOnly);
                        let reduced = state.session_service.fold_control_state(&client.id).await.unwrap();
                        assert!(!reduced.connection_ready);
                        assert_eq!(reduced.original_decision_nonces.as_slice(), std::slice::from_ref(&nonce));
                        if request_id == "pending-permission" {
                            client.actual().resolve_permission(nonce, ApprovalDecision::Allow, None).await.unwrap();
                        } else if request_id == "pending-url" {
                            // This HTTP path must use the Original responder: no Current
                            // session exists, and the worker is still constructing it.
                            let delivery = crate::server::api::resolve_elicitation(
                                State(state.clone()), Path((client.id.clone(), nonce.0.clone())), None, None,
                                Ok(Json(serde_json::from_value(json!({"action":"open_callback", "callback_url":callback_url})).unwrap())),
                            );
                            let listener = async {
                                use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                                let (stream, _) = callback_listener.accept().await.unwrap();
                                let mut stream = BufReader::new(stream);
                                let mut request = String::new();
                                stream.read_line(&mut request).await.unwrap();
                                assert!(request.starts_with("GET /callback?state=synthetic&code=synthetic HTTP/1.1"));
                                loop {
                                    request.clear();
                                    assert_ne!(stream.read_line(&mut request).await.unwrap(), 0);
                                    if request == "\r\n" { break; }
                                }
                                stream.get_mut().write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                            };
                            let (response, ()) = tokio::join!(delivery, listener);
                            assert_eq!(response.into_response().status(), StatusCode::NO_CONTENT);
                        } else {
                            client.actual().resolve_elicitation(nonce, serde_json::from_value(json!({
                                "action": "accept", "answers": {"name": "Original"}
                            })).unwrap()).await.unwrap();
                        }
                        let answered = native.reply().await;
                        assert_eq!(answered["id"], request_id);
                        assert!(answered.get("error").is_none(), "{answered}");
                        assert!(answered.get("result").is_some(), "{answered}");
                        if request_id == "pending-url" {
                            assert_eq!(answered["result"]["action"], "accept");
                        }
                    }
                    // Answering Original requests never establishes Current readiness.
                    assert!(client.actual().test_pending_responders().lock().await.is_empty());
                    let reduced = state
                        .session_service
                        .fold_control_state(&client.id)
                        .await
                        .unwrap();
                    assert!(reduced.pending_elicitations.is_empty());
                    assert!(!reduced.connection_ready);
                    assert!(reduced.original_decision_nonces.is_empty());
                    assert!(state.acp_event_store.pending_approval_requests(&client.id).is_empty());

                    stage = "genuine constructor readiness";
                    native
                        .send(json!({
                            "jsonrpc": "2.0", "id": constructor_id,
                            "result": if target == "load" { json!({}) } else { json!({"sessionId": "elicitation-native"}) }
                        }))
                        .await;
                    client.ready().await;
                    stage = "Native prompt request";
                    client
                        .send_prompt("answer the native question", &[])
                        .await
                        .unwrap();
                    let prompt_id = prompt_received.await.unwrap();
                    stage = "Current question publication";
                    native
                        .send(json!({
                            "jsonrpc": "2.0", "id": "current-question",
                            "method": "elicitation/create", "params": question
                        }))
                        .await;
                    let elicitation = loop {
                        tokio::select! {
                            response = native.reply() => {
                                panic!("Current question returned before user resolution: {response}")
                            }
                            event = client.next_event() => match event.expect("managed publication") {
                                Event::ElicitationRequested { elicitation } => break elicitation,
                                Event::AgentStartupError { message, .. } => panic!("{message}"),
                                Event::AcpConnectionUnavailable { .. } => {
                                    panic!("original Native must remain connected")
                                }
                                _ => {}
                            }
                        }
                    };
                    let reduced = state
                        .session_service
                        .fold_control_state(&client.id)
                        .await
                        .unwrap();
                    assert_eq!(reduced.pending_elicitations.len(), 1);
                    assert_eq!(reduced.pending_elicitations[0], elicitation);
                    assert_eq!(elicitation.message, "Please enter your name");
                    stage = "HTTP resolution";
                    let resolution = serde_json::from_value(json!({
                        "action": "accept", "answers": {"name": "Ada"}
                    }))
                    .unwrap();
                    let response = crate::server::api::resolve_elicitation(
                        State(state.clone()),
                        Path((client.id.clone(), elicitation.nonce.0.clone())),
                        None,
                        None,
                        Ok(Json(resolution)),
                    )
                    .await
                    .into_response();
                    assert_eq!(response.status(), StatusCode::NO_CONTENT);
                    stage = "Native answer";
                    let answered = native.reply().await;
                    assert_eq!(answered["id"], "current-question");
                    assert_eq!(answered["result"]["action"], "accept", "{answered}");
                    assert_eq!(answered["result"]["content"]["name"], "Ada", "{answered}");
                    stage = "resolution publication";
                    loop {
                        if let Event::ElicitationResolved { nonce, .. } =
                            client.next_event().await.expect("managed resolution")
                        {
                            assert_eq!(nonce, elicitation.nonce);
                            break;
                        }
                    }
                    let reduced = state
                        .session_service
                        .fold_control_state(&client.id)
                        .await
                        .unwrap();
                    assert!(reduced.pending_elicitations.is_empty());
                    assert!(client.actual().test_pending_responders().lock().await.is_empty());
                    stage = "genuine prompt completion";
                    native
                        .send(json!({
                            "jsonrpc": "2.0", "id": prompt_id,
                            "result": {"stopReason": "end_turn"}
                        }))
                        .await;
                    loop {
                        if let Event::Stopped { .. } = client
                            .next_event()
                            .await
                            .expect("managed prompt completion")
                        {
                            break;
                        }
                    }
                    assert_eq!(
                        state.acp_event_store.has_in_flight_main_turn(&client.id).unwrap(),
                        crate::acp::event_store::ControlKnowledge::Known(false)
                    );
                    assert_eq!(
                        native.requests(),
                        ["initialize", constructor_method, "session/prompt"]
                    );
                    stage = "owned shutdown";
                    client.shutdown().await.unwrap();
                }))
                .await;
                observed.unwrap_or_else(|_| panic!("managed elicitation timed out during {stage}"));
                }
            })
        })
        .await;
    }
}
mod session_identity {
    use crate::acp::acp_client::session_identity::RequestPolicy;
    use agent_client_protocol::v1::schema::SessionId;
    use std::sync::Arc;
    #[tokio::test]
    #[serial_test::serial]
    async fn admitted_callbacks_share_progress_but_exclude_identity_writes() {
        use futures_util::FutureExt as _;
        crate::server::managed::with_managed(|host| {
            Box::pin(async move {
                let directory = host.tempdir();
                let (config, peer) =
                    host.native_peer(directory.path().into(), "codex", "codex", |request| {
                        let result = match request["method"].as_str() {
                            Some("initialize") => {
                                serde_json::json!({"protocolVersion":1,"agentCapabilities":{}})
                            }
                            Some("session/new") => {
                                serde_json::json!({"sessionId":"shared-native-root"})
                            }
                            _ => serde_json::json!({}),
                        };
                        Some(
                            serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
                        )
                    });
                let mut client = host.spawn(config, "shared-native-admission").await.unwrap();
                client.ready().await;
                let control = client.actual().test_control();
                let ingress = Arc::clone(&control.ingress);
                let old = ingress.current().expect("actual Original result");
                let scope = ingress.capture_request();
                let request = ingress
                    .request(&scope, &old, RequestPolicy::ParentOnly)
                    .await
                    .unwrap()
                    .expect("committed Original admission");
                peer.send(
                    serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId":old,"update":{"sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"progress while read admission is held"}}
                    }}),
                )
                .await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        match client.next_event().await {
                            Some(crate::acp::state::Event::AgentMessageChunk { text, .. })
                                if text == "progress while read admission is held" =>
                            {
                                break
                            }
                            Some(_) => {}
                            None => panic!("actual native stream ended before progress"),
                        }
                    }
                })
                .await
                .expect("native progress cannot wait for the held admission");
                let second = ingress
                    .request(&scope, &old, RequestPolicy::ParentOnly)
                    .now_or_never()
                    .expect("another admitted callback shares the session")
                    .unwrap()
                    .expect("committed Original admission");
                drop(second);
                let mut transition = std::pin::pin!(ingress.fence.write());
                assert!(futures_util::poll!(transition.as_mut()).is_pending());
                let mut stale =
                    std::pin::pin!(ingress.request(&scope, &old, RequestPolicy::ParentOnly));
                assert!(
                    futures_util::poll!(stale.as_mut()).is_pending(),
                    "queued writer excludes later readers"
                );
                drop(request);
                let transition = transition.await;
                ingress.revoke_requests();
                drop(transition);
                assert!(
                    stale.await.is_err(),
                    "old admission must be rechecked after the write"
                );
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn candidate_callback_cannot_overtake_original_replay_commit() {
        crate::server::managed::with_managed(|host| {
            Box::pin(async move {
                let directory = host.tempdir();
                let (config, _peer) =
                    host.native_peer(directory.path().into(), "codex", "codex", |request| {
                        let result = match request["method"].as_str() {
                            Some("initialize") => {
                                serde_json::json!({"protocolVersion":1,"agentCapabilities":{}})
                            }
                            Some("session/new") => {
                                serde_json::json!({"sessionId":"candidate-native-root"})
                            }
                            _ => serde_json::json!({}),
                        };
                        Some(
                            serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
                        )
                    });
                let client = host
                    .spawn(config, "candidate-native-admission")
                    .await
                    .unwrap();
                client.ready().await;
                let control = client.actual().test_control();
                let ingress = Arc::clone(&control.ingress);
                let id = ingress.current().expect("actual Original result");
                let restore = ingress.test_restore_original();
                let generation = {
                    let _guard = ingress.fence.write().await;
                    ingress.begin()
                };
                ingress.resolve(Some(generation), id.clone());
                let scope = ingress.capture_request();
                let mut request =
                    std::pin::pin!(ingress.request(&scope, &id, RequestPolicy::ParentOnly));
                let commit = ingress
                    .fence
                    .try_write()
                    .expect("AwaitCommit holds no read guard");
                assert!(restore());
                ingress.test_finish(id.clone());
                assert!(
                    futures_util::poll!(request.as_mut()).is_pending(),
                    "callback cannot overtake commit replay"
                );
                drop(commit);
                drop(
                    request
                        .await
                        .unwrap()
                        .expect("committed Original admission"),
                );
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn requests_from_a_child_obey_the_policy() {
        crate::server::managed::with_managed(|host| {
            Box::pin(async move {
                let directory = host.tempdir();
                let (config, peer) =
                    host.native_peer(directory.path().into(), "codex", "codex", |request| {
                        let result = match request["method"].as_str() {
                            Some("initialize") => {
                                serde_json::json!({"protocolVersion":1,"agentCapabilities":{}})
                            }
                            Some("session/new") => {
                                serde_json::json!({"sessionId":"policy-native-root"})
                            }
                            _ => serde_json::json!({}),
                        };
                        Some(
                            serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
                        )
                    });
                let client = host.spawn(config, "child-native-policy").await.unwrap();
                client.ready().await;
                let control = client.actual().test_control();
                let ingress = Arc::clone(&control.ingress);
                let root = ingress.current().expect("actual Original result");
                let scope = ingress.capture_request();
                let child = SessionId::from("c1");
                assert!(ingress
                    .request(&scope, &child, RequestPolicy::ParentOrChild)
                    .await
                    .is_err());
                peer.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":root,"update":{"sessionUpdate":"subagent_update","sessionId":child}
            }})).await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while ingress.child_route(&child).is_none() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the actual native parent declares its child");
                assert!(ingress
                    .request(&scope, &child, RequestPolicy::ParentOrChild)
                    .await
                    .is_ok());
                let refused = ingress
                    .request(&scope, &child, RequestPolicy::ParentOnly)
                    .await
                    .map(|_| ())
                    .unwrap_err();
                assert_eq!(
                    refused.message,
                    "subagent sessions cannot make this request"
                );
                assert!(ingress
                    .request(&scope, &root, RequestPolicy::ParentOnly)
                    .await
                    .is_ok());
            })
        })
        .await;
    }
}
mod spawn {
    use crate::acp::acp_client::{test_helpers::reset_fake_spawn_config, SpawnConfig};
    use crate::acp::state::Event;
    /// A stdio agent with configured replies; after its first prompt response,
    /// later explicit prompts complete on the same native session.
    #[cfg(unix)]
    fn scripted_config(
        dir: &std::path::Path,
        load_session: bool,
        replies: &[(&str, &str)],
        stored: Option<&str>,
    ) -> SpawnConfig {
        let mut cases = format!(
            "    *'\"method\":\"initialize\"'*)\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"protocolVersion\":1,\"agentCapabilities\":{{\"loadSession\":{load_session}}}}}}}\\n' \"$id\" ;;\n"
        );
        for (method, body) in replies {
            if *method == "session/prompt" {
                cases.push_str(&format!(
                    "    *'\"method\":\"{method}\"'*)\n      if [ \"$prompted\" = 1 ]; then\n        printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"stopReason\":\"end_turn\"}}}}\\n' \"$id\"\n      else\n        prompted=1\n        printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,{body}}}\\n' \"$id\"\n      fi ;;\n"
                ));
            } else {
                cases.push_str(&format!(
                    "    *'\"method\":\"{method}\"'*)\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,{body}}}\\n' \"$id\" ;;\n"
                ));
            }
        }
        let script = format!(
            "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -En 's/.*\"id\":(\"[^\"]*\"|[0-9]+).*/\\1/p')\n  case $line in\n{cases}  esac\ndone\n"
        );
        let path = dir.join("agent.sh");
        std::fs::write(&path, script).unwrap();
        let cwd = dir.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut config = reset_fake_spawn_config(&path, &cwd);
        config.stored_acp_session_id = stored.map(Into::into);
        config
    }

    /// Collect through the actual terminal publication. Native custody may
    /// outlive a failed establishment, so channel closure is not a terminal.
    #[cfg(unix)]
    async fn terminal_events(
        events: &mut tokio::sync::broadcast::Receiver<crate::server::AcpBroadcastFrame>,
        id: &str,
    ) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut kinds = Vec::new();
        loop {
            let frame = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("actual failed constructor reaches a terminal")
                .expect("constructor observer must not close or lose publications");
            if frame.session_id != id {
                continue;
            }
            match frame.event.as_ref() {
                Event::SessionContextReset { reason, .. } => kinds.push(format!("reset:{reason}")),
                Event::RateLimit { info } => kinds.push(format!("rate_limit:{}", info.kind)),
                Event::Stopped { reason, .. } => {
                    kinds.push(format!("stopped:{reason}"));
                    break;
                }
                Event::AgentStartupError { message, .. } => {
                    panic!("recoverable failure surfaced a startup error: {message}")
                }
                _ => {}
            }
        }
        kinds
    }

    /// Unsupported-session prose on a prompt is not permission to drop identity.
    /// A subsequent explicit prompt uses the same SDK connection and native PID.
    #[cfg(unix)]
    #[tokio::test]
    async fn recoverable_startup_failures_do_not_surface_startup_errors() {
        crate::server::managed::with_managed(|scope| Box::pin(async move {
        let dir = scope.tempdir();
        let config = scripted_config(
            dir.path(),
            true,
            &[
                ("session/load", r#""result":{}"#),
                ("session/new", r#""result":{"sessionId":"sid-1"}"#),
                (
                    "session/prompt",
                    r#""error":{"code":-32602,"message":"Unsupported ACP session"}"#,
                ),
            ],
            Some("sid-stored"),
        );
        let mut client = scope.spawn(config, "scripted-prompt-failure")
            .await.expect("real managed Native constructor");
        client.ready().await;
        let owner = client.connected_runner().expect("actual original Native owner");
        let selected = client.selected_native_session();
        let mut events = Vec::new();
        for (text, reason) in [
            ("continue", "prompt_rejected"),
            ("next explicit input", "prompt_complete"),
        ] {
            client.send_prompt(text, &[]).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let event = client.next_event().await.expect("same Native must yield data");
                    let stopped = matches!(&event, Event::Stopped { reason: got, .. } if got == reason);
                    events.push(event);
                    if stopped {
                        break;
                    }
                }
            })
            .await
            .expect("explicit turn ends");
            assert_eq!(client.connected_runner(), Some(owner));
        }
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::PromptRuntimeError { .. }))
                .count(),
            1
        );
        assert!(events.iter().any(|event| matches!(event, Event::AcpSessionAssigned { acp_session_id, .. } if acp_session_id == &selected)));
        assert!(!events.iter().any(|event| matches!(
            event,
            Event::SessionContextReset { .. } | Event::AgentStartupError { .. }
        )));
        client.shutdown().await.expect("shut down the fixture client");

        // #3514: a limit hit at `session/new` parks the session instead of
        // failing startup and burning the restart budget.
        {
            let dir = scope.tempdir();
            let config = scripted_config(
                dir.path(),
                false,
                &[(
                    "session/new",
                    r#""error":{"code":-32603,"message":"Internal error","data":{"details":"You have hit your limit","errorKind":"rate_limit"}}"#,
                )],
                None,
            );
            let (id, mut events) = scope.create_observed(config, "scripted-new-limit").await;
            let kinds = terminal_events(&mut events, &id).await;
            assert_eq!(kinds, ["rate_limit:rate_limit", "stopped:rate_limited"]);
            assert!(!scope.state.acp_event_store.replay_from(&id, 0).unwrap().iter()
                .any(|stored| matches!(stored.event.as_ref(), Event::AcpSessionAssigned { .. })));
        }
        })).await;
    }
}
mod steer {
    use crate::acp::acp_client::test_helpers::reset_fake_spawn_config;
    use crate::acp::acp_client::COMPACTION_FOLD_OBSERVED;
    use crate::acp::state::Event;
    use agent_client_protocol::v1::schema::SessionId;
    #[cfg(unix)]
    fn write_compacting_fake_agent(
        dir: &std::path::Path,
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let capture = dir.join("capture.ndjson");
        let script_path = dir.join("fake-compacting-agent.sh");
        let script = r#"#!/bin/sh
CAPTURE=__CAPTURE__
new_count=0

while IFS= read -r line; do
  printf '%s\n' "$line" >> "$CAPTURE"
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false},"_meta":{"steering":{"supported":true}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      new_count=$((new_count + 1))
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sid-%s"}}\n' "$id" "$new_count"
      if [ "$new_count" -gt 1 ]; then
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Compacting... from old conversation"}}}}\n'
      fi
      ;;
    *'"method":"_session/steering"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"outcome":"injected"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Compacting..."}}}}\n' "$new_count"
      while [ -d "__DIR__" ] && [ ! -f "$CAPTURE.prompt-release" ]; do sleep 0.01; done
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Compacting completed."}}}}\n' "$new_count"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#
        .replace("__CAPTURE__", capture.to_str().expect("utf8 tmp path"))
        .replace("__DIR__", dir.to_str().expect("utf8 tmp path"));
        std::fs::write(&script_path, script).expect("write fake agent script");
        (script_path, capture)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn follow_up_during_compaction_is_rejected_instead_of_steered() {
        managed_compaction_regression(None).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_compaction_start_survives_registry_and_lifecycle_contention() {
        for lifecycle in [false, true] {
            managed_compaction_regression(Some((lifecycle, true))).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_compaction_completion_survives_registry_and_lifecycle_contention() {
        for lifecycle in [false, true] {
            managed_compaction_regression(Some((lifecycle, false))).await;
        }
    }

    #[cfg(unix)]
    async fn release_captured_compaction_through_contention(
        client: &crate::server::managed::ManagedClient,
        captured: tokio::sync::oneshot::Receiver<()>,
        release: tokio::sync::oneshot::Sender<()>,
        lifecycle: bool,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(10), captured)
            .await
            .expect("actual Native compaction cue reaches its captured SDK boundary")
            .unwrap();
        let storage = crate::session::Storage::open_reference("test").unwrap();
        let registry = (!lifecycle).then(|| {
            crate::process::worker_registry::try_registry_lock(&client.id)
                .unwrap()
                .expect("hold actual original registry exclusion")
        });
        let native = lifecycle.then(|| {
            storage
                .acquire_instance_lifecycle_lock(&client.id)
                .expect("hold actual original lifecycle exclusion")
        });
        let state = client.actual().test_connection_state();
        let key = std::sync::Arc::as_ptr(&state) as usize;
        struct FoldObservation(usize);
        impl Drop for FoldObservation {
            fn drop(&mut self) {
                COMPACTION_FOLD_OBSERVED.lock().unwrap().remove(&self.0);
            }
        }
        let _observation = FoldObservation(key);
        let (folded, folded_wait) = tokio::sync::oneshot::channel();
        assert!(COMPACTION_FOLD_OBSERVED
            .lock()
            .unwrap()
            .insert(key, folded)
            .is_none());
        let (busy, observed) = tokio::sync::oneshot::channel();
        assert!(state
            .test_prompt_admission_busy
            .lock()
            .unwrap()
            .replace(busy)
            .is_none());
        release.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), observed)
            .await
            .expect("the captured Native cue encounters actual guard contention")
            .unwrap();
        // Keep the real exclusion held after observed guard contention.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_millis(3001)).await;
        let folded = tokio::time::timeout(std::time::Duration::from_secs(1), folded_wait).await;
        tokio::time::resume();
        folded
            .expect("runtime fold passes its former cutoff while exclusion remains held")
            .unwrap();
        drop(native);
        drop(registry);
    }

    #[cfg(unix)]
    async fn managed_compaction_regression(contended: Option<(bool, bool)>) {
        crate::server::managed::with_managed(move |scope| {
            Box::pin(async move {
                let tmp = scope.tempdir();
                let (script, capture) = write_compacting_fake_agent(tmp.path());
                let mut config = reset_fake_spawn_config(&script, tmp.path());
                config.spec.description = "scripted compacting fake".into();
                let mut client = scope
                    .spawn(config, "compact-3219")
                    .await
                    .expect("spawn real managed original with compacting Native");
                client.ready().await;
                for generation in 1..=2 {
                    if generation > 1 {
                        std::fs::remove_file(tmp.path().join("capture.ndjson.prompt-release"))
                            .unwrap();
                    }
                    let native_sid = format!("sid-{generation}");
                    let start_gate = contended.filter(|(_, start)| *start).map(|_| {
                        let (entered, captured) = tokio::sync::oneshot::channel();
                        let (release, released) = tokio::sync::oneshot::channel();
                        assert!(client
                            .actual()
                            .test_connection_state()
                            .test_session_update
                            .lock()
                            .unwrap()
                            .replace((SessionId::new(native_sid.as_str()), (entered, released)))
                            .is_none());
                        (captured, release)
                    });
                    let before_compaction =
                        scope.state.acp_event_store.highest_seq(&client.id).unwrap();
                    client
                        .send_prompt("/compact", &[])
                        .await
                        .expect("send /compact");
                    if let (Some((lifecycle, _)), Some((captured, release))) =
                        (contended, start_gate)
                    {
                        release_captured_compaction_through_contention(
                            &client, captured, release, lifecycle,
                        )
                        .await;
                    }

                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                    loop {
                        let started = scope
                            .state
                            .acp_event_store
                            .replay_from(&client.id, before_compaction)
                            .unwrap()
                            .iter()
                            .any(|stored| {
                                matches!(
                                    stored.event.as_ref(),
                                    Event::ConversationCompactionStarted
                                ) && stored.metadata.scope
                                    == crate::acp::event_sender::EventScope::SessionCurrent
                                    && stored
                                        .metadata
                                        .reported_session_id
                                        .as_ref()
                                        .map(|sid| sid.0.as_ref())
                                        == Some(native_sid.as_str())
                            });
                        if started {
                            break;
                        }
                        tokio::time::timeout_at(deadline, client.next_event())
                            .await
                            .expect("current Native compaction starts")
                            .expect("event channel closed");
                    }
                    let history = scope
                        .state
                        .acp_event_store
                        .replay_from(&client.id, 0)
                        .unwrap();
                    let mut projected = crate::acp::state::AcpState::new(
                        crate::acp::state::AcpSessionId(client.id.clone()),
                        crate::acp::state::AgentName("claude".into()),
                        None,
                    );
                    for stored in &history {
                        projected
                            .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                            .unwrap();
                    }
                    projected.steering = true;
                    assert_eq!(
                        crate::acp::dispatch::decide(
                            &projected,
                            crate::acp::dispatch::WorkerLiveness {
                                running: true,
                                idle_dormant: false,
                                rate_limit_parked: false,
                            },
                        ),
                        crate::acp::dispatch::PromptDispatch::Queued {
                            reason: crate::acp::dispatch::QueueReason::Compacting,
                        },
                        "generation {generation}; active={}, compacting={}; frames={:?}; wire={}",
                        projected.turn_active,
                        projected.compacting,
                        history
                            .iter()
                            .map(|stored| (stored.seq, stored.event.as_ref(), &stored.metadata))
                            .collect::<Vec<_>>(),
                        std::fs::read_to_string(&capture).unwrap(),
                    );

                    let follow_up = format!("also check the tests in conversation {generation}");
                    client
                        .send_prompt(&follow_up, &[])
                        .await
                        .expect("send follow-up");

                    let mut completion_gate = contended.filter(|(_, start)| !*start).map(|_| {
                        let (entered, captured) = tokio::sync::oneshot::channel();
                        let (release, released) = tokio::sync::oneshot::channel();
                        assert!(client
                            .actual()
                            .test_connection_state()
                            .test_session_update
                            .lock()
                            .unwrap()
                            .replace((SessionId::new(native_sid.as_str()), (entered, released)))
                            .is_none());
                        (captured, release)
                    });
                    let mut saw_rejected = false;
                    let mut saw_stopped = false;
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                    loop {
                        let ev = tokio::time::timeout_at(deadline, client.next_event())
                            .await
                            .expect("timed out waiting for PromptRejected + Stopped")
                            .expect("event channel closed");
                        match ev {
                            Event::PromptRejected { reason, text, .. } => {
                                assert_eq!(reason, "agent_busy");
                                assert_eq!(
                                    text, follow_up,
                                    "the retry pill retains the refused input"
                                );
                                saw_rejected = true;
                                std::fs::write(
                                    tmp.path().join("capture.ndjson.prompt-release"),
                                    "release",
                                )
                                .unwrap();
                                if let (Some((lifecycle, _)), Some((captured, release))) =
                                    (contended, completion_gate.take())
                                {
                                    release_captured_compaction_through_contention(
                                        &client, captured, release, lifecycle,
                                    )
                                    .await;
                                }
                            }
                            Event::Stopped { reason, .. } if reason == "prompt_complete" => {
                                saw_stopped = true;
                            }
                            _ => {}
                        }
                        let completed = scope
                            .state
                            .acp_event_store
                            .replay_from(&client.id, before_compaction)
                            .unwrap()
                            .iter()
                            .any(|stored| {
                                matches!(stored.event.as_ref(), Event::ConversationCompacted)
                                    && stored.metadata.scope
                                        == crate::acp::event_sender::EventScope::SessionCurrent
                                    && stored
                                        .metadata
                                        .reported_session_id
                                        .as_ref()
                                        .map(|sid| sid.0.as_ref())
                                        == Some(native_sid.as_str())
                            });
                        if saw_rejected && saw_stopped && completed {
                            break;
                        }
                    }
                    assert!(
                        saw_rejected,
                        "a follow-up refused during compaction must emit PromptRejected so the \
             user gets a Retry pill instead of a silently swallowed message"
                    );

                    let wire = std::fs::read_to_string(&capture).expect("read capture");
                    assert!(
            !wire.contains("\"method\":\"_session/steering\""),
            "the follow-up must not be steered into the compaction turn;\nwire capture:\n{wire}"
        );
                    let completed = scope
                        .state
                        .acp_event_store
                        .replay_from(&client.id, projected.last_seq)
                        .unwrap();
                    for stored in completed {
                        projected
                            .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                            .unwrap();
                    }
                    assert!(!projected.compacting, "real completion releases compaction");
                    let expected_sid = format!("sid-{}", generation + 1);
                    let reset = client.reset_session("/clear").await.unwrap();
                    assert!(matches!(
                        &reset,
                        crate::acp::acp_client::ResetSessionOutcome::Reset { new_acp_session_id }
                            if new_acp_session_id == &expected_sid
                    ), "reset after compaction {generation}: {reset:?}");
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                    loop {
                        let event = tokio::time::timeout_at(deadline, client.next_event())
                            .await
                            .expect("old conversation update arrives after reset")
                            .expect("event channel closed");
                        if matches!(event, Event::AgentMessageChunk { text, .. }
                        if text == "Compacting... from old conversation")
                        {
                            break;
                        }
                    }
                    for stored in scope
                        .state
                        .acp_event_store
                        .replay_from(&client.id, projected.last_seq)
                        .unwrap()
                    {
                        projected
                            .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                            .unwrap();
                    }
                    assert!(
                        !projected.compacting,
                        "old Native SID cannot block new conversation"
                    );
                }
                client.shutdown().await.expect("shut down the fixture client");
            })
        })
        .await;
    }

    /// A refused prompt hands back what the user typed, never the default
    /// instructions the agent was sent with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn rejected_prompt_returns_the_original_text() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let tmp = scope.tempdir();
                let (script, capture) = write_compacting_fake_agent(tmp.path());
                let mut config = reset_fake_spawn_config(&script, tmp.path());
                config.spec.description = "scripted compacting fake".into();
                let mut client = scope.spawn(config, "original-text").await.unwrap();
                client.ready().await;

                client
                    .actual()
                    .send_prompt_as("Be terse.\n\n/compact", "/compact", &[])
                    .await
                    .expect("send /compact");
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let ev = tokio::time::timeout_at(deadline, client.next_event())
                        .await
                        .expect("timed out waiting for the compaction to start")
                        .expect("event channel closed");
                    if matches!(&ev, Event::ConversationCompactionStarted) {
                        break;
                    }
                }
                client
                    .actual()
                    .send_prompt_as(
                        "Be terse.\n\nalso check the tests",
                        "also check the tests",
                        &[],
                    )
                    .await
                    .expect("send follow-up");

                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let ev = tokio::time::timeout_at(deadline, client.next_event())
                        .await
                        .expect("timed out waiting for PromptRejected")
                        .expect("event channel closed");
                    if let Event::PromptRejected { text, .. } = &ev {
                        assert_eq!(text, "also check the tests");
                        std::fs::write(tmp.path().join("capture.ndjson.prompt-release"), "release")
                            .unwrap();
                        break;
                    }
                }
                let wire = std::fs::read_to_string(&capture).expect("read capture");
                assert!(
                    wire.contains("Be terse.\\n\\n/compact"),
                    "the agent still receives the instructions;\nwire capture:\n{wire}"
                );
                client
                    .shutdown()
                    .await
                    .expect("shut down the fixture client");
            })
        })
        .await;
    }
}
mod reset {
    use crate::acp::acp_client::session_identity::RequestPolicy;
    use crate::server::managed::with_managed;
    use agent_client_protocol::v1::schema::SessionId;
    use std::sync::Arc;

    #[tokio::test]
    #[serial_test::serial]
    async fn reset_continuation_waits_for_original_registry_without_reissuing_new() {
        with_managed(|scope| Box::pin(async move {
            let directory = scope.tempdir();
            let requests = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
            let received = Arc::clone(&requests);
            let mut new_sessions = 0;
            let (config, _native) = scope.native_peer(
                directory.path().into(), "gemini", "gemini", move |request| {
                    received.lock().unwrap().push(request.clone());
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                        "session/new" => {
                            new_sessions += 1;
                            serde_json::json!({"sessionId":format!("reset-original-{new_sessions}")})
                        }
                        "session/prompt" => serde_json::json!({"stopReason":"end_turn"}),
                        other => panic!("unexpected Native request: {other}"),
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                },
            );
            let mut client = scope.spawn(config, "reset-original-contention").await.unwrap();
            client.ready().await;
            let actual = client.actual();
            let (gate, release, entered) = scope.gate();
            assert!(actual.test_connection_state().test_establishment_usable.lock().unwrap().replace(gate).is_none());
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let proposal = client.prepare_reset(deadline).await;
            let reset = actual.reset_session("/clear", proposal, deadline, deadline + Duration::from_secs(5));
            tokio::pin!(reset);
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::select! {
                    result = reset.as_mut() => panic!("reset completed before the gate: {result:?}"),
                    result = entered => result.expect("the continuation reaches the gate"),
                }
            }).await.expect("reset continuation gate deadline");
            let registry = crate::process::worker_registry::try_registry_lock(&client.id)
                .unwrap().expect("hold the original physical runner's registry");
            let (busy, observed) = oneshot::channel();
            assert!(actual.test_connection_state().test_prompt_admission_busy.lock().unwrap().replace(busy).is_none());
            assert!(release.release());
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::select! {
                    busy = observed => busy.expect("the continuation observes physical exclusion"),
                    result = reset.as_mut() => panic!("reset completed before exclusion released: {result:?}"),
                }
            }).await.expect("the real reset continuation reaches its physical guard");
            assert_eq!(requests.lock().unwrap().iter().filter(|request| request["method"] == "session/new").count(), 2);
            drop(registry);
            let outcome = reset.await.unwrap();
            assert!(matches!(&outcome, ResetSessionOutcome::Reset { new_acp_session_id }
                if new_acp_session_id == "reset-original-2"), "{outcome:?}");
            assert_eq!(actual.selected_native_session(), "reset-original-2");
            client.send_prompt("new explicit input after reset", &[]).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(event) = client.next_event().await {
                    if matches!(event, Event::Stopped { reason, .. } if reason == "prompt_complete") {
                        return;
                    }
                }
                panic!("original Native ended before its prompt terminal");
            }).await.unwrap();
            let requests = requests.lock().unwrap();
            assert_eq!(requests.iter().filter(|request| request["method"] == "session/new").count(), 2);
            let prompts = requests.iter().filter(|request| request["method"] == "session/prompt").collect::<Vec<_>>();
            assert_eq!(prompts.len(), 1);
            assert_eq!(prompts[0]["params"]["sessionId"], "reset-original-2");
        })).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reset_write_fence_releases_or_expires_with_an_actual_read_admission() {
        for expire in [false, true] {
            with_managed(|scope| Box::pin(async move {
                let directory = scope.tempdir();
                let received = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
                let observed = Arc::clone(&received);
                let mut new_sessions = 0;
                let (config, native) = scope.native_peer(directory.path().into(), "gemini", "gemini", move |request| {
                    observed.lock().unwrap().push(request.clone());
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                        "session/new" => {
                            let id = if new_sessions == 0 { "s-fence-reset" } else { "s-fence-reset-reset-1" };
                            new_sessions += 1;
                            serde_json::json!({"sessionId":id})
                        }
                        other => panic!("unexpected Native request while testing the read fence: {other}"),
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                });
                let mut client = scope.spawn(config, "actual-reset-read-admission").await.unwrap();
                client.ready().await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if matches!(client.next_event().await, Some(Event::AcpSessionAssigned {
                            acp_session_id, connection_ready: true, native_subject: Some(_),
                        }) if acp_session_id == "s-fence-reset") { break; }
                    }
                }).await.expect("the initial real assignment precedes the measured reset interval");
                let actual = client.actual();
                let ingress = Arc::clone(&actual.test_control().ingress);
                let old = SessionId::new("s-fence-reset");
                assert_eq!(ingress.current(), Some(old.clone()));
                let original = ingress.capture_request();
                drop(ingress.request(&original, &old, RequestPolicy::ParentOnly).await.unwrap());
                let bound = if expire { Duration::from_millis(100) } else { Duration::from_secs(10) };
                let deadline = tokio::time::Instant::now() + bound;
                let proposal = client.prepare_reset(deadline).await;
                let state = actual.test_connection_state();
                let mut held = Some(state.test_read_callback_duration().await);
                assert!(!ingress.has_parked());
                let (waiting, entered) = oneshot::channel();
                assert!(state.test_fresh_write_pending.lock().unwrap().replace(waiting).is_none());
                let reset = actual.reset_session("/clear", proposal, deadline, deadline + Duration::from_secs(5));
                tokio::pin!(reset);
                tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::select! {
                        entered = entered => entered.unwrap(),
                        result = reset.as_mut() => panic!("reset settled before the write fence: {result:?}"),
                    }
                }).await.expect("reset reaches the write fence");
                assert_eq!(ingress.current(), Some(old.clone()));
                assert_eq!(received.lock().unwrap().iter().filter(|request| request["method"] == "session/new").count(), 1);
                let later = state.test_read_callback_duration();
                tokio::pin!(later);
                assert!(futures_util::poll!(later.as_mut()).is_pending());
                if expire {
                    let outcome = reset.as_mut().await.unwrap();
                    match outcome {
                        ResetSessionOutcome::Failed { message } => {
                            assert_eq!(message, "reset deadline expired while callbacks were in flight");
                        }
                        ResetSessionOutcome::Unknown { message } => {
                            assert_eq!(message, "agent did not settle session/new before the reset deadline");
                        }
                        outcome => panic!("reset bypassed the callback fence: {outcome:?}"),
                    }
                    assert!(held.is_some());
                    drop(later.as_mut().await);
                    native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId":"s-fence-reset","update":{"sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"non-parked progress after expiry"}}
                    }})).await;
                    tokio::time::timeout(Duration::from_secs(10), async {
                        let mut original_expiry = false;
                        let mut original_stopped = false;
                        let mut progress = false;
                        while !original_stopped || !progress {
                            match client.next_event().await {
                                Some(Event::PromptRuntimeError { message, .. }) => {
                                    assert_eq!(
                                        message,
                                        "reset deadline expired while callbacks were in flight"
                                    );
                                    original_expiry = true;
                                }
                                Some(Event::Stopped { reason, .. })
                                    if reason == "session_reset_failed" =>
                                {
                                    assert!(original_expiry);
                                    original_stopped = true;
                                }
                                Some(Event::AgentMessageChunk { text, .. })
                                    if text == "non-parked progress after expiry" =>
                                {
                                    progress = true;
                                }
                                Some(Event::AgentStartupError { .. }
                                    | Event::AcpConnectionUnavailable { .. }) =>
                                {
                                    panic!("callback-fence expiry must preserve its original Native");
                                }
                                Some(_) => {}
                                None => panic!("original ingress ended after fence expiry"),
                            }
                        }
                        assert!(original_expiry);
                    }).await.expect("expiry releases original SDK progress while its non-parked admission remains held");
                    assert_eq!(ingress.current(), Some(old.clone()));
                    assert_eq!(received.lock().unwrap().iter().filter(|request| request["method"] == "session/new").count(), 1);
                    drop(held.take());
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                    let proposal = client.prepare_reset(deadline).await;
                    assert!(matches!(actual.reset_session("/clear", proposal, deadline, deadline + Duration::from_secs(5)).await.unwrap(),
                        ResetSessionOutcome::Reset { new_acp_session_id } if new_acp_session_id == "s-fence-reset-reset-1"));
                } else {
                    drop(held.take());
                    let (outcome, later_guard) = futures_util::join!(reset.as_mut(), later.as_mut());
                    assert!(matches!(outcome.unwrap(), ResetSessionOutcome::Reset { new_acp_session_id }
                        if new_acp_session_id == "s-fence-reset-reset-1"));
                    drop(later_guard);
                }
                let fresh = SessionId::new("s-fence-reset-reset-1");
                assert_eq!(ingress.current(), Some(fresh.clone()));
                assert!(ingress.request(&original, &old, RequestPolicy::ParentOnly).await.is_err());
                let current = ingress.capture_request();
                drop(ingress.request(&current, &fresh, RequestPolicy::ParentOnly).await.unwrap());
                let mut interval = Vec::new();
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let event = client.next_event().await.expect("the actual reset's event stream remains live");
                        let complete = matches!(&event, Event::Stopped { reason, .. } if reason == "session_reset");
                        assert!(!matches!(event, Event::AgentStartupError { .. } | Event::AcpConnectionUnavailable { .. }));
                        interval.push(event);
                        if complete { break; }
                    }
                }).await.expect("actual Fresh completion reaches its durable session_reset boundary");
                let transitions: Vec<_> = interval.iter().filter(|event| matches!(event,
                    Event::SessionCleared | Event::SessionContextReset { .. }
                    | Event::AcpSessionAssigned { connection_ready: true, native_subject: Some(_), .. }
                    | Event::Stopped { .. })).collect();
                assert!(matches!(transitions.as_slice(), [Event::SessionCleared,
                    Event::SessionContextReset { .. }, Event::AcpSessionAssigned { acp_session_id, connection_ready: true, .. },
                    Event::Stopped { reason, .. }] if acp_session_id == "s-fence-reset-reset-1" && reason == "session_reset"), "{interval:?}");
                let received = received.lock().unwrap();
                let new: Vec<_> = received.iter().filter(|request| request["method"] == "session/new").collect();
                assert_eq!(new.len(), 2);
                assert_ne!(new[0]["id"], new[1]["id"]);
                assert!(received.iter().all(|request| matches!(request["method"].as_str(), Some("initialize" | "session/new"))));
            })).await;
        }
    }

    use crate::acp::acp_client::ResetSessionOutcome;

    use crate::acp::acp_client::commands::ClientCmd;
    use crate::acp::acp_client::test_helpers::reset_fake_spawn_config;
    use crate::acp::state::Event;
    use crate::server::managed::{ManagedClient as AcpClient, ManagedScope};
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tokio::sync::oneshot;

    /// A scripted stdio agent (#2979): mints `sid-1`, `sid-2`, ... per
    /// `session/new` (each with a `thought_level` option), acks config
    /// requests, and answers each prompt with a chunk then a response. Hold
    /// flags gate the prompt response, the second `session/new`, or the second
    /// config request until the matching release file exists. Every request is
    /// captured before its gate.
    #[derive(Default)]
    struct FakeAgent {
        hold_prompt: bool,
        hold_reset_new: bool,
        hold_reset_config: bool,
    }

    impl FakeAgent {
        fn write(self, dir: &Path) -> (PathBuf, PathBuf) {
            let capture = dir.join("capture.ndjson");
            let script_path = dir.join("fake-reset-agent.sh");
            let script = r#"#!/bin/sh
CAPTURE=__CAPTURE__
HOLD=__HOLD__
RESET_NEW_HOLD=__RESET_NEW_HOLD__
RESET_CONFIG_HOLD=__RESET_CONFIG_HOLD__
count=0
config_count=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$CAPTURE"
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      count=$((count+1))
      if [ "$count" -eq 2 ] && [ "$RESET_NEW_HOLD" = true ]; then
        while [ -d "__DIR__" ] && [ ! -f "$CAPTURE.new-release" ]; do sleep 0.01; done
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sid-%d","configOptions":[{"id":"effort","name":"Reasoning Effort","category":"thought_level","type":"select","currentValue":"default","options":[{"value":"default","name":"Default"},{"value":"high","name":"High"}]}]}}\n' "$id" "$count"
      ;;
    *'"method":"session/set_config_option"'*)
      config_count=$((config_count+1))
      if [ "$config_count" -eq 2 ] && [ "$RESET_CONFIG_HOLD" = true ]; then
        while [ -d "__DIR__" ] && [ ! -f "$CAPTURE.config-release" ]; do sleep 0.01; done
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-%d","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}}}\n' "$count"
      if [ "$HOLD" = true ]; then
        while [ -d "__DIR__" ] && [ ! -f "$CAPTURE.prompt-release" ]; do sleep 0.01; done
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#
            .replace("__CAPTURE__", capture.to_str().unwrap())
            .replace("__DIR__", dir.to_str().unwrap())
            .replace("__HOLD__", &self.hold_prompt.to_string())
            .replace("__RESET_NEW_HOLD__", &self.hold_reset_new.to_string())
            .replace("__RESET_CONFIG_HOLD__", &self.hold_reset_config.to_string());
            std::fs::write(&script_path, script).unwrap();
            (script_path, capture)
        }

        async fn spawn(
            self,
            scope: &mut ManagedScope,
            dir: &Path,
            name: &str,
            effort: Option<&str>,
        ) -> (AcpClient, PathBuf) {
            let (script, capture) = self.write(dir);
            let mut config = reset_fake_spawn_config(&script, dir);
            config.default_effort = effort.map(Into::into);
            let client = scope
                .spawn(config, name)
                .await
                .expect("spawn scripted fake agent");
            client.ready().await;
            (client, capture)
        }
    }

    fn requests(capture: &Path, method: &str) -> usize {
        let wire = std::fs::read_to_string(capture).unwrap();
        wire.matches(&format!("\"method\":\"{method}\"")).count()
    }

    async fn wait_for_captured_requests(capture: &Path, method: &str, count: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while requests(capture, method) < count {
            assert!(
                std::time::Instant::now() < deadline,
                "adapter did not receive {method}"
            );
            // Keeps paused time stationary until native I/O reaches the RPC.
            tokio::task::yield_now().await;
        }
    }

    async fn wait_for_captured_replies(capture: &Path, id: &str, count: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let wire = std::fs::read_to_string(capture).unwrap();
            let replies = wire
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|reply| reply["id"] == id && reply.get("method").is_none())
                .count();
            if replies >= count {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Native did not receive reply {id}: {wire}"
            );
            tokio::task::yield_now().await;
        }
    }

    /// Collect events until one matches `done`, returning all of them.
    async fn events_until(client: &mut AcpClient, done: impl Fn(&Event) -> bool) -> Vec<Event> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut events = Vec::new();
        loop {
            let event = tokio::time::timeout_at(deadline, client.next_event())
                .await
                .expect("timed out waiting for events")
                .expect("event channel closed");
            let finished = done(&event);
            events.push(event);
            if finished {
                return events;
            }
        }
    }

    async fn reset_with_deadline(
        client: &AcpClient,
        deadline: tokio::time::Instant,
    ) -> ResetSessionOutcome {
        let proposal = client.prepare_reset(deadline).await;
        reset_with_proposal(client, proposal, deadline).await
    }

    async fn reset_with_proposal(
        client: &AcpClient,
        proposal: std::sync::Arc<crate::acp::supervisor::LiveFreshProposal>,
        deadline: tokio::time::Instant,
    ) -> ResetSessionOutcome {
        let (respond_to, response) = oneshot::channel();
        client
            .actual()
            .test_command_sender()
            .send(ClientCmd::ResetSession {
                text: "/new".into(),
                deadline,
                proposal,
                respond_to,
            })
            .await
            .unwrap();
        tokio::time::timeout_at(deadline + Duration::from_secs(4), response)
            .await
            .expect("connection task must answer the reset")
            .unwrap()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_reset_distinguishes_an_explicit_refusal_from_an_unconfirmed_reply() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                for (reply, expected) in [
                    (r#"printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"refused"}}\n' "$id""#, "refused"),
                    (r#"printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":false}}\n' "$id""#, "unconfirmed"),
                    ("exit 0", "unconfirmed"),
                    (r#"printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sid-2","configOptions":false}}\n' "$id""#, "confirmed"),
                ] {
                    let temp = scope.tempdir();
                    let (path, capture) = FakeAgent::default().write(temp.path());
                    let script = std::fs::read_to_string(&path).unwrap();
                    let branch = "      count=$((count+1))";
                    let script = script.replacen(
                        branch,
                        &format!("{branch}\n      if [ \"$count\" -eq 2 ]; then {reply}; continue; fi"),
                        1,
                    );
                    std::fs::write(&path, script).unwrap();
                    let client = scope.spawn(
                        reset_fake_spawn_config(&path, temp.path()),
                        "reset-reply",
                    ).await.unwrap();
                    client.ready().await;
                    let actual = match client.reset_session("/new").await.unwrap() {
                        ResetSessionOutcome::Failed { message } if message.contains("refused") => "refused",
                        ResetSessionOutcome::Unknown { .. } => "unconfirmed",
                        ResetSessionOutcome::Reset { new_acp_session_id } if new_acp_session_id == "sid-2" => "confirmed",
                        outcome => panic!("unexpected reset outcome: {outcome:?}"),
                    };
                    assert_eq!(actual, expected, "{reply}");
                    if expected == "unconfirmed" {
                        assert!(client.send_prompt("must not reach an uncertain conversation", &[]).await.is_err());
                        assert_eq!(requests(&capture, "session/prompt"), 0);
                    }
                    assert_eq!(requests(&capture, "session/new"), 2);
                    client.shutdown().await.expect("shut down the fixture client");
                    scope.finish_conversation_case().await;
                }
            })
        }).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_opencode_empty_reply_recovers_provider_error() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let temp = scope.tempdir();
                let db = temp.path().join("opencode.db");
                let store = rusqlite::Connection::open(&db).unwrap();
                store.execute_batch(
                        r#"CREATE TABLE session_message (
                            session_id TEXT, type TEXT, time_created INTEGER, data TEXT
                        );
                        INSERT INTO session_message VALUES (
                            'sid-1', 'assistant', 0,
                            '{"error":{"message":"historical provider error"}}'
                        );"#,
                    )
                    .unwrap();
                scope.save_environment(&["OPENCODE_DB"]);
                std::env::set_var("OPENCODE_DB", &db);
                let (path, capture) = FakeAgent::default().write(temp.path());
                let release = temp.path().join("capture.ndjson.prompt-release");
                let script = std::fs::read_to_string(&path)
                    .unwrap()
                    .replace("\ncount=0\n", "\ncount=0\nprompts=0\n")
                    .replace(
                        r#"    *'"method":"session/prompt"'*)"#,
                        r#"    *'"method":"session/prompt"'*)
      prompts=$((prompts+1))
      if [ "$prompts" -le 2 ]; then
        if [ "$prompts" -eq 2 ]; then
          while [ -f "$CAPTURE" ] && [ ! -f "$CAPTURE.prompt-release" ]; do sleep 0.01; done
        fi
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-%d","update":{"sessionUpdate":"usage_update","used":10,"size":1000}}}\n' "$count"
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
        continue
      fi"#,
                    );
                std::fs::write(&path, script).unwrap();
                let mut config = reset_fake_spawn_config(&path, temp.path());
                config.agent_key = "opencode".into();
                config.tool = "opencode".into();
                let mut client = scope.spawn(config, "opencode-recovered-error").await.unwrap();
                client.ready().await;

                client.send_prompt("no current error", &[]).await.unwrap();
                let events = identity_events_until_stop(&mut client).await;
                assert!(!events.iter().any(|event| matches!(event, Event::PromptRuntimeError { .. })));
                assert!(matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason == "prompt_complete"));

                client.send_prompt("hello", &[]).await.unwrap();
                wait_for_captured_requests(&capture, "session/prompt", 2).await;
                store.execute(
                    "INSERT INTO session_message VALUES ('sid-1', 'assistant', ?1, ?2)",
                    rusqlite::params![
                        crate::time::Timestamp::now().as_millis(),
                        r#"{"error":{"message":"provider refused this prompt"}}"#,
                    ],
                ).unwrap();
                std::fs::write(&release, "").unwrap();

                let events = identity_events_until_stop(&mut client).await;
                assert!(events.iter().any(|event| matches!(event,
                    Event::PromptRuntimeError { message, evidence: Some(evidence), .. }
                        if message == "provider refused this prompt"
                            && evidence.source == crate::session::ErrorEvidenceSource::TranscriptRecovery
                )), "{events:#?}");
                assert!(events.iter().any(|event| matches!(event,
                    Event::Stopped { reason, .. } if reason == "prompt_failed"
                )));

                client.send_prompt("try again", &[]).await.unwrap();
                let events = identity_events_until_stop(&mut client).await;
                assert_eq!(identity_texts(&events), ["working"]);
                assert!(!events.iter().any(|event| matches!(event, Event::PromptRuntimeError { .. })));
                assert!(matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason == "prompt_complete"));
                client.shutdown().await.unwrap();
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn foreign_native_observations_do_not_select_current_identity() {
        crate::server::managed::with_managed(|scope| Box::pin(async move { let tmp = scope.tempdir();
    let (script, capture) = FakeAgent::default().write(tmp.path());
    let source = std::fs::read_to_string(&script).unwrap();
    let foreign = r#"      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"foreign","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"FOREIGN"}}}}\n'
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"foreign","update":{"sessionUpdate":"usage_update","used":9876,"size":10000}}}\n'
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"foreign","update":{"sessionUpdate":"current_mode_update","currentModeId":"foreign-mode"}}}\n'
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"foreign","update":{"sessionUpdate":"compaction_update","compactionId":"foreign-compaction","status":"in_progress"}}}\n'
          if [ "$count" -eq 2 ]; then
    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"LATE"}}}}\n'
          fi
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-%d","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"OWN-CONTROL"}}}}\n' "$count"
    "#;
    std::fs::write(
        &script,
        source.replace(
            "      if [ \"$HOLD\" = true ]",
            &format!("{foreign}      if [ \"$HOLD\" = true ]"),
        ),
    )
    .unwrap();
    let mut client = scope.spawn(reset_fake_spawn_config(&script, tmp.path()), "native-guard")
    .await
    .unwrap();
    client.ready().await;
    let mut observed = Vec::new();
    for generation in 1..=2 {
        if generation == 2 {
            assert!(matches!(
                client.reset_session("/new").await.unwrap(),
                ResetSessionOutcome::Reset { .. }
            ));
            loop {
                let event = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    client.next_event(),
                )
                .await
                .unwrap()
                .unwrap();
                if matches!(event, Event::Stopped { .. }) {
                    break;
                }
            }
        }
        client.send_prompt("hello", &[]).await.unwrap();
        loop {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(10), client.next_event())
                    .await
                    .unwrap()
                    .unwrap();
            match event {
                Event::AgentMessageChunk { text, .. } => observed.push(text),
                Event::Stopped { .. } => break,
                _ => {}
            }
        }
    }
    client.shutdown().await.unwrap();
    let wire = std::fs::read_to_string(capture).unwrap();
    let requests: Vec<serde_json::Value> = wire
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let prompt_ids: Vec<&str> = requests
        .iter()
        .filter(|request| request["method"] == "session/prompt")
        .map(|request| request["params"]["sessionId"].as_str().unwrap())
        .collect();
    assert_eq!(prompt_ids, ["sid-1", "sid-2"]);
    assert!(!requests
        .iter()
        .any(|request| request["method"] == "session/load"));
    assert_eq!(observed.iter().filter(|text| text.as_str() == "OWN-CONTROL").count(), 2);
    assert!(observed.iter().any(|text| text == "FOREIGN"));
    assert!(observed.iter().any(|text| text == "LATE"));
    let history = scope.state.acp_event_store.replay_from(&client.id, 0).unwrap();
    for stored in history {
        if stored.metadata.reported_session_id.as_ref().is_some_and(|id| id.0.as_ref() == "foreign")
            || matches!(stored.event.as_ref(), Event::AgentMessageChunk { text, .. } if text == "LATE") {
            assert_eq!(stored.metadata.scope, crate::acp::event_sender::EventScope::HistoryOnly);
            assert!(stored.metadata.native_origin.is_some());
            assert!(stored.metadata.reported_session_id.is_some());
        }
    } })).await;
    }

    fn write_early_identity_agent(dir: &std::path::Path) -> std::path::PathBuf {
        let script = dir.join("early-identity.sh");
        std::fs::write(&script, r#"#!/bin/sh
count=0
sid=''
update() {
  printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$1" "$2"
}
user() {
  printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$1" "$2"
}
while IFS= read -r line; do
  printf '%s\n' "$line" >> "__CAPTURE__"
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"fork":{}}}}}\n' "$id" ;;
    *'"method":"session/new"'*)
      count=$((count+1)); sid="sid-$count"
      update "$sid" "early-$count"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$id" "$sid" ;;
    *'"method":"session/fork"'*)
      sid=child
      update "$sid" early-fork
      user "$sid" user-history
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$id" "$sid" ;;
    *'"method":"session/load"'*)
      sid=$(printf '%s' "$line" | sed -En 's/.*"sessionId":"([^"]+)".*/\1/p')
      update "$sid" history
      user "$sid" user-history
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    *'"method":"session/prompt"'*)
      user "$sid" user-live
      update "$sid" live
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
  esac
done
"#.replace("__CAPTURE__", &dir.join("identity-capture.ndjson").to_string_lossy())).unwrap();
        script
    }

    async fn identity_events_until_stop(client: &mut AcpClient) -> Vec<Event> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut events = Vec::new();
        loop {
            let event = tokio::time::timeout_at(deadline, client.next_event())
                .await
                .unwrap()
                .unwrap();
            let stopped = matches!(event, Event::Stopped { .. });
            events.push(event);
            if stopped {
                return events;
            }
        }
    }

    fn identity_texts(events: &[Event]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::AgentMessageChunk { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn native_identity_preserves_pre_response_new_fork_and_load_updates() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                // Only replayed user messages of an import or fork are recorded (#5224).
                for (operation, imported, expected, expected_user) in [
                    ("new", false, vec!["early-1", "live"], vec![]),
                    (
                        "fork",
                        false,
                        vec!["early-fork", "live"],
                        vec!["user-history"],
                    ),
                    (
                        "fork",
                        true,
                        vec!["early-fork", "live"],
                        vec!["user-history"],
                    ),
                    ("load", true, vec!["history", "live"], vec!["user-history"]),
                    ("load", false, vec!["live"], vec![]),
                ] {
                    let temp = scope.tempdir();
                    let script = write_early_identity_agent(temp.path());
                    let mut config = reset_fake_spawn_config(&script, temp.path());
                    if operation == "fork" {
                        config.agent_key = "claude".into();
                        config.tool = "claude".into();
                        config.fork_from = Some("parent".into());
                    }
                    if operation == "load" {
                        config.stored_acp_session_id = Some("stored".into());
                    }
                    config.seed_history_replay = imported;
                    let mut client = scope
                        .spawn(config, format!("early-{operation}"))
                        .await
                        .unwrap();
                    client.ready().await;
                    client.send_prompt("hello", &[]).await.unwrap();
                    let events = identity_events_until_stop(&mut client).await;
                    client.shutdown().await.unwrap();
                    assert_eq!(
                        identity_texts(&events),
                        expected,
                        "operation={operation} imported={imported}"
                    );
                    let user: Vec<&str> = events
                        .iter()
                        .filter_map(|event| match event {
                            Event::UserPromptSent { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    assert_eq!(
                        user, expected_user,
                        "user chunks: operation={operation} imported={imported}"
                    );
                    scope.finish_conversation_case().await;
                }
            })
        })
        .await;
    }

    #[tokio::test]
    async fn native_fork_certifies_pre_result_user_history_once_without_current_scope() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let phase = std::cell::Cell::new("priming parent");
                tokio::time::timeout(Duration::from_secs(30), async {
                    let directory = scope.tempdir();
                    let (prime_config, _) =
                        scope.native_peer(directory.path().into(), "claude", "claude", |request| {
                            let id = request.get("id")?;
                            Some(match request["method"].as_str().unwrap() {
                                "initialize" => serde_json::json!({
                                    "jsonrpc":"2.0","id":id,"result":{
                                        "protocolVersion":1,"agentCapabilities":{}
                                    }
                                }),
                                "session/new" => serde_json::json!({
                                    "jsonrpc":"2.0","id":id,"result":{"sessionId":"parent"}
                                }),
                                other => panic!("unexpected original operation: {other}"),
                            })
                        });
                    let original = Box::pin(scope.spawn(prime_config, "fork-prefix-parent"))
                        .await
                        .unwrap();
                    original.ready().await;
                    let (fork_result, fork_requested) = oneshot::channel();
                    let mut fork_result = Some(fork_result);
                    let (config, native) = scope.native_peer(
                        directory.path().into(),
                        "claude",
                        "claude",
                        move |request| {
                            let id = request.get("id")?;
                            match request["method"].as_str().unwrap() {
                                "initialize" => Some(serde_json::json!({
                                    "jsonrpc":"2.0","id":id,"result":{
                                        "protocolVersion":1,
                                        "agentCapabilities":{"sessionCapabilities":{"fork":{}}}
                                    }
                                })),
                                "session/fork" => {
                                    assert_eq!(request["params"]["sessionId"], "parent");
                                    fork_result.take().unwrap().send(id.clone()).unwrap();
                                    None
                                }
                                "session/prompt" => Some(serde_json::json!({
                                    "jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}
                                })),
                                other => panic!("unexpected child operation: {other}"),
                            }
                        },
                    );
                    let (gate, release, entered) = scope.gate();
                    scope.configure_sdk(crate::acp::acp_client::SdkTestOptions {
                        update: Some(gate),
                        ..Default::default()
                    });
                    phase.set("creating child");
                    let mut child =
                        Box::pin(scope.fork_after(original, config, "fork-prefix-child")).await;
                    phase.set("awaiting actual fork request");
                    let result_id = fork_requested.await.unwrap();
                    native
                        .send(serde_json::json!({
                            "jsonrpc":"2.0","method":"session/update","params":{
                                "sessionId":"child","update":{
                                    "sessionUpdate":"user_message_chunk",
                                    "content":{"type":"text","text":"original fork history"}
                                }
                            }
                        }))
                        .await;
                    // The runner holds this Native prefix until its original receipt exists.
                    native
                        .send(serde_json::json!({
                            "jsonrpc":"2.0","id":result_id,"result":{"sessionId":"child"}
                        }))
                        .await;
                    phase.set("awaiting SDK prefix admission");
                    entered.await.unwrap();
                    assert!(release.release());
                    phase.set("awaiting child readiness");
                    child.ready().await;
                    phase.set("awaiting actual child terminal");
                    child.send_prompt("after fork", &[]).await.unwrap();
                    let events = identity_events_until_stop(&mut child).await;
                    assert_eq!(
                        events
                            .iter()
                            .filter(|event| matches!(
                                event, Event::UserPromptSent { text, .. }
                                    if text == "original fork history"
                            ))
                            .count(),
                        1,
                        "the SDK-admitted prefix survives the result exactly once"
                    );
                    phase.set("retiring child");
                    child.shutdown().await.unwrap();
                    let stored = scope
                        .state
                        .acp_event_store
                        .replay_from(&child.id, 0)
                        .unwrap();
                    let prefix: Vec<_> = stored
                        .iter()
                        .filter(|stored| {
                            matches!(
                                stored.event.as_ref(), Event::UserPromptSent { text, .. }
                                    if text == "original fork history"
                            )
                        })
                        .collect();
                    assert_eq!(prefix.len(), 1);
                    assert_eq!(
                        prefix[0].metadata.scope,
                        crate::acp::event_sender::EventScope::HistoryOnly
                    );
                    assert_eq!(
                        prefix[0]
                            .metadata
                            .reported_session_id
                            .as_ref()
                            .unwrap()
                            .0
                            .as_ref(),
                        "child"
                    );
                    assert!(prefix[0].metadata.native_origin.is_some());
                })
                .await
                .unwrap_or_else(|_| panic!("original fork prefix deadline during {}", phase.get()));
            })
        })
        .await;
    }

    #[tokio::test]
    async fn native_identity_preserves_reset_prefix_once_in_default_clear_projection() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let temp = scope.tempdir();
                let script = write_early_identity_agent(temp.path());
                let source = std::fs::read_to_string(&script).unwrap().replace(
                    "      update \"$sid\" \"early-$count\"",
                    r#"      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"plan","entries":[{"content":"native-plan-%s","priority":"medium","status":"pending"}]}}}\n' "$sid" "$count"
      update "$sid" "early-$count""#,
                );
                std::fs::write(&script, source).unwrap();
                let mut client = scope
                    .spawn(reset_fake_spawn_config(&script, temp.path()), "early-reset")
                    .await
                    .unwrap();
                client.ready().await;
                let owner = client.connected_runner().unwrap();
                let lease = client.lease.clone();
                let generation = scope.state.instances.read().await.iter()
                    .find(|row| row.id == client.id).unwrap().lifecycle_generation;
                let previous_session = client.selected_native_session();
                assert!(owner.birth_fingerprint.is_some(), "the real physical owner has a captured birth");
                client.send_prompt("first", &[]).await.unwrap();
                identity_events_until_stop(&mut client).await;
                let before = scope.state.session_service.fold_control_state(&client.id).await.unwrap();
                let old_plan = before.current_plan.as_ref().expect("the first real Native New published its plan");
                assert_eq!(old_plan.steps.iter().map(|step| step.title.as_str()).collect::<Vec<_>>(),
                    ["native-plan-1"]);
                let outcome = client.reset_session("/new").await.unwrap();
                let ResetSessionOutcome::Reset { new_acp_session_id } = outcome else {
                    panic!("genuine Native New must settle: {outcome:?}");
                };
                let events = identity_events_until_stop(&mut client).await;
                assert_eq!(identity_texts(&events), ["early-2"]);
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, Event::SessionCleared))
                        .count(),
                    1
                );
                assert!(events.iter().any(|event| matches!(event, Event::PlanUpdated { plan }
                    if plan.steps.iter().any(|step| step.title == "native-plan-2"))));
                let after_clear = scope.state.session_service.fold_control_state(&client.id).await.unwrap();
                let new_plan = after_clear.current_plan.as_ref()
                    .expect("the late certified clear must retain the genuine New pre-response plan");
                assert_eq!(new_plan.steps.iter().map(|step| step.title.as_str()).collect::<Vec<_>>(),
                    ["native-plan-2"], "the canonical reduced state retains only the new Native plan");
                assert_eq!(client.selected_native_session(), new_acp_session_id);
                assert_eq!(client.connected_runner(), Some(owner));
                assert_eq!(client.lease, lease);
                assert_eq!(scope.state.instances.read().await.iter()
                    .find(|row| row.id == client.id).unwrap().lifecycle_generation, generation);
                client
                    .send_prompt("after the selected reset", &[])
                    .await
                    .unwrap();
                let after = identity_events_until_stop(&mut client).await;
                assert_eq!(identity_texts(&after), ["live"]);
                let mut transcript = crate::acp::transcript::TranscriptModel::new();
                for stored in scope
                    .state
                    .acp_event_store
                    .replay_from(&client.id, 0)
                    .unwrap()
                {
                    transcript.apply_recorded_event(stored.seq,stored.event.as_ref(),None,&stored.metadata);
                }
                assert_eq!(
                    transcript
                        .rows()
                        .iter()
                        .map(|row| row.text.matches("early-2").count())
                        .sum::<usize>(),
                    1
                );
                let mut visible = transcript.rows().to_vec();
                let clear = visible.iter().find(|row| {
                    row.kind == crate::acp::transcript::TranscriptRowKind::SessionCleared
                }).expect("the actual late clear has a transcript row");
                let cut = clear.clear_after_seq.expect("Fresh clear carries its certified original boundary");
                let clear_seq = clear.seq;
                let prefix = visible.iter().find(|row| row.text.contains("early-2"))
                    .expect("the actual New prefix retains its creation position");
                assert!(cut < prefix.seq && prefix.seq < clear_seq,
                    "the genuine prefix physically precedes the late clear but follows its certified cut");
                crate::acp::transcript::project_transcript_clear_boundaries(&mut visible);
                let clear_index = visible.iter().rposition(|row| {
                    row.kind == crate::acp::transcript::TranscriptRowKind::SessionCleared
                }).unwrap();
                let default_visible = &visible[clear_index + 1..];
                assert_eq!(default_visible.iter().map(|row| row.text.matches("early-2").count())
                    .sum::<usize>(), 1, "the default clear view must show the New prefix once");
                assert!(!default_visible.iter().any(|row| row.text.contains("early-1") || row.text == "first"));
                assert!(default_visible.iter().any(|row| row.text.contains("live")));
                let wire =
                    std::fs::read_to_string(temp.path().join("identity-capture.ndjson")).unwrap();
                let requests: Vec<serde_json::Value> = wire
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(
                    requests
                        .iter()
                        .filter(|request| request["method"] == "session/new")
                        .count(),
                    2
                );
                let prompt = requests
                    .iter()
                    .rev()
                    .find(|request| request["method"] == "session/prompt")
                    .unwrap();
                assert_eq!(prompt["params"]["sessionId"], new_acp_session_id);
                let prompts: Vec<_> = requests.iter()
                    .filter(|request| request["method"] == "session/prompt").collect();
                assert_eq!(prompts.len(), 2, "only the two explicit user inputs reach Native");
                assert_eq!(prompts[0]["params"]["sessionId"], previous_session);
                assert_eq!(prompts[1]["params"]["sessionId"], new_acp_session_id);
                client.shutdown().await.unwrap();
            })
        })
        .await;
    }

    #[tokio::test]
    async fn native_identity_rejects_foreign_callbacks_without_side_effects() {
        crate::server::managed::with_managed(|scope| Box::pin(async move { let temp = scope.tempdir();
    let (script, capture) = FakeAgent::default().write(temp.path());
    let denied_file = temp.path().join("foreign-write");
    let denied_command = temp.path().join("foreign-terminal");
    let own_file = temp.path().join("own-write");
    let mut callbacks = Vec::new();
    for (method, params) in [
        (
            "fs/read_text_file",
            serde_json::json!({"sessionId":"foreign","path":script}),
        ),
        (
            "fs/write_text_file",
            serde_json::json!({"sessionId":"foreign","path":denied_file,"content":"foreign"}),
        ),
        (
            "terminal/create",
            serde_json::json!({"sessionId":"foreign","command":"/bin/sh","args":["-c",format!("touch '{}'", denied_command.display())]}),
        ),
        (
            "terminal/output",
            serde_json::json!({"sessionId":"foreign","terminalId":"foreign-terminal"}),
        ),
        (
            "terminal/wait_for_exit",
            serde_json::json!({"sessionId":"foreign","terminalId":"foreign-terminal"}),
        ),
        (
            "terminal/kill",
            serde_json::json!({"sessionId":"foreign","terminalId":"foreign-terminal"}),
        ),
        (
            "terminal/release",
            serde_json::json!({"sessionId":"foreign","terminalId":"foreign-terminal"}),
        ),
        (
            "session/request_permission",
            serde_json::json!({"sessionId":"foreign","toolCall":{"toolCallId":"foreign-tool","title":"Foreign request"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}),
        ),
        (
            "elicitation/create",
            serde_json::json!({"sessionId":"foreign","mode":"form","message":"Foreign question","requestedSchema":{"type":"object","properties":{}}}),
        ),
    ] {
        callbacks.push(
            serde_json::json!({"jsonrpc":"2.0","id":method,"method":method,"params":params}),
        );
    }
    callbacks.push(serde_json::json!({"jsonrpc":"2.0","id":"own","method":"fs/write_text_file","params":{"sessionId":"sid-1","path":own_file,"content":"own"}}));
    let injected = callbacks
        .iter()
        .map(|request| {
            format!(
                "      printf '%s\\n' '{}'\n",
                request.to_string().replace('\'', "'\"'\"'")
            )
        })
        .collect::<String>();
    let source = std::fs::read_to_string(&script).unwrap();
    std::fs::write(
        &script,
        source.replace(
            r#"    *'"method":"session/prompt"'*)"#,
            &format!("    *'\"method\":\"session/prompt\"'*)\n{injected}"),
        ),
    )
    .unwrap();
    let mut client = scope.spawn(reset_fake_spawn_config(&script, temp.path()), "callback-guard")
    .await
    .unwrap();
    client.ready().await;
    client.send_prompt("exercise callbacks", &[]).await.unwrap();
    let events = identity_events_until_stop(&mut client).await;
    for request in &callbacks {
        wait_for_captured_replies(&capture, request["id"].as_str().unwrap(), 1).await;
    }
    client.shutdown().await.unwrap();
    assert!(!denied_file.exists());
    assert!(!denied_command.exists());
    assert_eq!(std::fs::read_to_string(own_file).unwrap(), "own");
    assert!(!events
        .iter()
        .any(|event| matches!(event, Event::ApprovalRequested { .. } | Event::ElicitationRequested { .. })));
    let wire = std::fs::read_to_string(capture).unwrap();
    let replies: Vec<serde_json::Value> = wire
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for request in &callbacks[..callbacks.len() - 1] {
        assert!(
            replies
                .iter()
                .any(|reply| reply["id"] == request["id"] && reply["error"]["code"] == -32602),
            "missing identity denial for {request}: {wire}"
        );
    }
    assert!(
        replies
            .iter()
            .any(|reply| reply["id"] == "own" && reply.get("result").is_some()),
        "own callback failed: {wire}"
    ); })).await;
    }

    #[tokio::test]
    async fn native_identity_reset_uses_original_result_not_buffered_update_ids() {
        crate::server::managed::with_managed(|scope| Box::pin(async move { for same_id in [false, true] {
        let temp = scope.tempdir();
        let script = write_early_identity_agent(temp.path());
        let reply = if same_id {
            r#"{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sid-1"}}"#
        } else {
            r#"{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"reset rejected"}}"#
        };
        let source = std::fs::read_to_string(&script).unwrap().replace(
            "      update \"$sid\" \"early-$count\"",
            &format!("      if [ \"$count\" -eq 2 ]; then\n        update sid-1 retained\n        update sid-2 rejected\n        printf '{reply}\\n' \"$id\"\n        sid=sid-1\n        continue\n      fi\n      update \"$sid\" \"early-$count\""),
        );
        std::fs::write(&script, source).unwrap();
        let mut client = scope.spawn(reset_fake_spawn_config(&script, temp.path()), format!("reset-rollback-{same_id}"))
        .await
        .unwrap();
        client.ready().await;
        client.send_prompt("before", &[]).await.unwrap();
        identity_events_until_stop(&mut client).await;
        let outcome = client.reset_session("/new").await.unwrap();
        assert_eq!(matches!(&outcome, ResetSessionOutcome::Reset { .. }), same_id, "{outcome:?}");
        let events = identity_events_until_stop(&mut client).await;
        assert_eq!(identity_texts(&events), ["retained", "rejected"]);
        if same_id {
            assert!(events.iter().any(|event| matches!(event, Event::SessionCleared)));
            assert_eq!(client.selected_native_session(), "sid-1");
            client.send_prompt("after the genuine New result", &[]).await.unwrap();
            assert_eq!(identity_texts(&identity_events_until_stop(&mut client).await), ["live"]);
        } else {
            assert!(matches!(outcome, ResetSessionOutcome::Failed { .. }));
            assert!(!events.iter().any(|event| matches!(event,
                Event::SessionCleared | Event::AcpSessionAssigned { .. }
            )));
            assert_eq!(client.selected_native_session(), "sid-1");
            client.send_prompt("after a refused clear", &[]).await.unwrap();
            assert_eq!(identity_texts(&identity_events_until_stop(&mut client).await), ["live"]);
        }
        for stored in scope.state.acp_event_store.replay_from(&client.id, 0).unwrap() {
            if matches!(stored.event.as_ref(), Event::AgentMessageChunk { text, .. } if text == "retained" || text == "rejected") {
                assert_eq!(stored.metadata.scope, crate::acp::event_sender::EventScope::HistoryOnly);
            }
        }
        let wire = std::fs::read_to_string(temp.path().join("identity-capture.ndjson")).unwrap();
        assert_eq!(wire.matches("\"method\":\"session/new\"").count(), 2);
        assert_eq!(wire.matches("\"method\":\"session/prompt\"").count(), 2);
        client.shutdown().await.unwrap();
        scope.finish_conversation_case().await;
    } })).await;
    }

    #[tokio::test]
    async fn original_fork_and_fresh_callbacks_precede_default_configuration() {
        async fn assert_owned_callback(capture: &Path, written: &Path, sid: &str) {
            let id = format!("callback-{sid}");
            wait_for_captured_replies(capture, &id, 1).await;
            let wire = std::fs::read_to_string(capture).unwrap();
            let replies: Vec<serde_json::Value> = wire
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .filter(|reply: &serde_json::Value| {
                    reply["id"] == id && reply.get("method").is_none()
                })
                .collect();
            assert_eq!(replies.len(), 1, "{wire}");
            assert_eq!(replies[0]["result"], serde_json::json!({}), "{wire}");
            assert_eq!(std::fs::read_to_string(written).unwrap(), sid);
        }

        crate::server::managed::with_managed(|scope| Box::pin(async move { for fork in [false, true] {
        let temp = scope.tempdir();
        let script = write_early_identity_agent(temp.path());
        let written = temp.path().join("owned-callback");
        let response = "      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"sessionId\":\"%s\"}}\\n' \"$id\" \"$sid\" ;;";
        let replacement = format!(
            r#"      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"%s","configOptions":[{{"id":"effort","name":"Effort","category":"thought_level","type":"select","currentValue":"high","options":[{{"value":"high","name":"High"}}]}},{{"id":"mode","name":"Mode","category":"mode","type":"select","currentValue":"code","options":[{{"value":"code","name":"Code"}}]}}]}}}}\n' "$id" "$sid"
          printf '{{"jsonrpc":"2.0","id":"callback-%s","method":"fs/write_text_file","params":{{"sessionId":"%s","path":"{}","content":"%s"}}}}\n' "$sid" "$sid" "$sid"
          callback_pending="callback-$sid" ;;"#,
            written.display()
        );
        let source = std::fs::read_to_string(&script)
            .unwrap()
            .replace(response, &replacement)
            // Defaults settle only after Native consumes its reverse reply.
            .replace(
                "    *'\"method\":\"session/prompt\"'*)",
                r#"    *'"method":"session/set_config_option"'*)
      if [ -n "$callback_pending" ]; then
        pending_config=$id
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id"
      fi ;;
    *'"id":"callback-'*)
      [ "$id" = "\"$callback_pending\"" ] || exit 1
      callback_pending=''
      if [ -n "$pending_config" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$pending_config"
        pending_config=''
      fi ;;
    *'"method":"session/prompt"'*)"#,
            )
            .replace("sid=\"sid-$count\"", "sid=\"native-$$-$count\"");
        std::fs::write(&script, source).unwrap();
        let mut config = reset_fake_spawn_config(&script, temp.path());
        config.default_mode = Some("code".into());
        config.default_effort = Some("high".into());
        if fork {
            config.agent_key = "claude".into();
            config.tool = "claude".into();
        }
        let capture = temp.path().join("identity-capture.ndjson");
        let mut client = if fork {
            let original = scope.spawn(config.clone(), "post-response-original").await.unwrap();
            original.ready().await;
            // Ready does not prove Native consumed its reverse reply.
            assert_owned_callback(&capture, &written, &original.selected_native_session()).await;
            scope.fork_after(original, config, "post-response-true").await
        } else {
            scope.spawn(config, "post-response-false").await.unwrap()
        };
        client.ready().await;
        client.send_prompt("before", &[]).await.unwrap();
        identity_events_until_stop(&mut client).await;
        let selected = client.selected_native_session();
        assert_owned_callback(&capture, &written, &selected).await;
        assert!(matches!(
            client.reset_session("/new").await.unwrap(),
            ResetSessionOutcome::Reset { .. }
        ));
        identity_events_until_stop(&mut client).await;
        let fresh = client.selected_native_session();
        assert_ne!(fresh, selected);
        assert_owned_callback(&capture, &written, &fresh).await;
        client.send_prompt("after", &[]).await.unwrap();
        identity_events_until_stop(&mut client).await;
        assert_eq!(requests(&capture, "session/prompt"), 2);
        assert_eq!(std::fs::read_to_string(&written).unwrap(), fresh);
        client.shutdown().await.unwrap();
        scope.finish_conversation_case().await;
    } })).await;
    }

    #[tokio::test]
    async fn replay_frame_overflow_durably_blocks_the_original_without_native_side_effects() {
        crate::server::managed::with_managed(|scope| Box::pin(async move {
    // Admit the entire ordinary runner backlog. Exceed even the reserved
    // bootstrap/replay slots to prove overflow cannot publish partial history.
    let cap = crate::acp::control_protocol::MAX_CONTROL_QUEUE_FRAMES;
    let overflow = cap
        + crate::acp::control_protocol::CONTROL_BOOTSTRAP_RESERVED_FRAMES
        + crate::acp::control_protocol::CONTROL_REPLAY_RESERVED_FRAMES
        + 1;
    for count in [cap, overflow] {
        let temp = scope.tempdir();
        let script = write_early_identity_agent(temp.path());
        let source = std::fs::read_to_string(&script)
            .unwrap()
            .replace(
                "      update \"$sid\" \"early-$count\"",
                &format!("      i=0\n      while [ \"$i\" -lt {count} ]; do update \"$sid\" \"item-$i\"; i=$((i+1)); done"),
            );
        std::fs::write(&script, source).unwrap();
        let mut client = scope.spawn(reset_fake_spawn_config(&script, temp.path()), format!("pending-limit-{count}"))
        .await
        .unwrap();
        // Bound inactivity, not the total time to drain the backlog.
        let mut texts = Vec::new();
        let mut assigned = false;
        let mut failed = false;
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), client.next_event())
                .await.expect("pending native replay stopped advancing").unwrap();
            match event {
                Event::AgentMessageChunk { text, .. } => texts.push(text),
                Event::AcpSessionAssigned { .. } => assigned = true,
                // The runner can truncate pre-announcement replay before SDK
                // buffering. Its rejected replay seal is an establishment
                // failure, not an invented transport outage.
                Event::AgentStartupError { .. } => {
                    failed = true;
                    break;
                }
                Event::AcpConnectionUnavailable { source, cause, .. } => {
                    assert_eq!(source, crate::acp::state::AcpConnectionSource::Sdk);
                    assert_eq!(cause, crate::acp::state::AcpConnectionCause::ProtocolEnded);
                    failed = true;
                    break;
                }
                _ => {}
            }
            if texts.len() == cap && assigned {
                break;
            }
        }
        if count == cap {
            assert!(!failed && assigned);
            assert_eq!(
                texts,
                (0..cap).map(|i| format!("item-{i}")).collect::<Vec<_>>()
            );
            client.send_prompt("still live", &[]).await.unwrap();
            assert_eq!(
                identity_texts(&identity_events_until_stop(&mut client).await),
                ["live"]
            );
            client.shutdown().await.expect("shut down the fixture client");
        } else {
            assert!(failed && !assigned && texts.is_empty(),
                "overflow must not publish incomplete replay: {texts:?}");
            assert!(client.send_prompt("overflow cannot issue work", &[]).await.is_err());
            let rows = crate::session::Storage::open_unwatched("test").unwrap()
                .load_instances_complete().unwrap();
            let row = rows.iter().find(|row| row.id == client.id).unwrap();
            assert!(matches!(&row.acp_establishment,
                Some(crate::acp::establishment::AcpEstablishment::Blocked { .. })),
                "overflow must durably block its original establishment: {:?}", row.acp_establishment);
            client.shutdown().await.expect("retire the exact original after overflow");
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(event) = client.next_event().await {
                    assert!(!matches!(event, Event::AgentMessageChunk { .. } | Event::AcpSessionAssigned { .. }));
                }
            }).await.expect("actual retirement closes the overflow observer");
            let capture = temp.path().join("identity-capture.ndjson");
            assert_eq!(requests(&capture, "session/new"), 1);
            for method in ["session/load", "session/fork", "session/prompt"] {
                assert_eq!(requests(&capture, method), 0, "overflow cannot issue {method}");
            }
        }
        scope.finish_conversation_case().await;
    } })).await;
    }

    #[tokio::test]
    async fn native_identity_failed_load_preserves_history_without_replacement() {
        crate::server::managed::with_managed(|scope| Box::pin(async move { let temp = scope.tempdir();
    let script = write_early_identity_agent(temp.path());
    let release = temp.path().join("release-failed-load");
    let source = std::fs::read_to_string(&script).unwrap().replace(
        "      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{}}\\n' \"$id\" ;;",
        &format!(
            "      while [ ! -f '{}' ]; do sleep 0.01; done\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"error\":{{\"code\":-32603,\"message\":\"stored session unavailable\"}}}}\\n' \"$id\" ;;",
            release.display()
        ),
    );
    std::fs::write(&script, source).unwrap();
    let mut config = reset_fake_spawn_config(&script, temp.path());
    config.stored_acp_session_id = Some("stored".into());
    config.seed_history_replay = true;
    let mut client = scope.spawn(config, "fallback-order")
        .await
        .unwrap();
    std::fs::write(&release, "").unwrap();
    let events = events_until(&mut client, |event| matches!(event, Event::AgentStartupError { .. })).await;
    assert!(client.send_prompt("no fallback", &[]).await.is_err());
    assert!(!events.iter().any(|event| matches!(event,
        Event::SessionContextReset { .. } | Event::SessionCleared | Event::AcpSessionAssigned { .. }
    )));
    assert_eq!(identity_texts(&events), ["history"]);
    let wire = std::fs::read_to_string(temp.path().join("identity-capture.ndjson")).unwrap();
    assert_eq!(wire.matches("\"method\":\"session/new\"").count(), 1, "only the genuine original may issue New");
    assert_eq!(wire.matches("\"method\":\"session/load\"").count(), 1);
    assert_eq!(wire.matches("\"method\":\"session/prompt\"").count(), 0);
    client.shutdown().await.unwrap(); })).await;
    }

    #[tokio::test]
    async fn fresh_write_timeout_does_not_duplicate_the_original_native_terminal() {
        crate::server::managed::with_managed(|scope| Box::pin(async move { let temp = scope.tempdir();
    let (reverse_entered, reverse_wait) = oneshot::channel();
    let (_release_reverse, reverse_release) = oneshot::channel();
    scope.configure_sdk(crate::acp::acp_client::SdkTestOptions {
            reverse_send: Some((reverse_entered, reverse_release)), ..Default::default()
        });
    let (script, capture) = FakeAgent::default().write(temp.path());
    let read_path = temp.path().join("accepted-original-read");
    std::fs::write(&read_path, "original callback content").unwrap();
    let callback = serde_json::json!({"jsonrpc":"2.0","id":"accepted-original-read","method":"fs/read_text_file","params":{"sessionId":"sid-1","path":read_path}});
    let source = std::fs::read_to_string(&script).unwrap().replace(
            "    *'\"method\":\"session/prompt\"'*)",
            &format!("    *'\"method\":\"session/prompt\"'*)\n      if [ \"$count\" -eq 1 ]; then printf '%s\\n' '{}'; fi", callback.to_string().replace('\'', "'\"'\"'")),
        );
    std::fs::write(&script, source).unwrap();
    let mut client = scope.spawn(reset_fake_spawn_config(&script, temp.path()), "callback-deadline")
        .await
        .unwrap();
    client.ready().await;
    client.send_prompt("request actual Original IO", &[]).await.unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    tokio::time::timeout_at(deadline, async {
            loop {
                if matches!(client.next_event().await.expect("the genuine prompt remains observable"),
                    Event::Stopped { .. }) { break; }
            }
        }).await.unwrap();
    tokio::time::timeout_at(deadline, reverse_wait)
            .await.unwrap().expect("the completed Original read retains genuine relay admission until Native write");
    let (write_pending, writing) = oneshot::channel();
    *client.actual().test_connection_state().test_fresh_write_pending.lock().unwrap() = Some(write_pending);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let proposal = client.prepare_reset(deadline).await;
    let result = {
            let reset = reset_with_proposal(&client, proposal, deadline);
            tokio::pin!(reset);
            tokio::select! {
                outcome = &mut reset => panic!("reset bypassed its accepted callback: {outcome:?}"),
                pending = writing => pending.expect("actual Fresh writer waits for the accepted callback"),
            }
            reset.await
        };
    let callback_deadline = "reset deadline expired while callbacks were in flight";
    match result {
        ResetSessionOutcome::Failed { message } => assert_eq!(message, callback_deadline),
        ResetSessionOutcome::Unknown { message } => assert_eq!(
            message,
            "agent did not settle session/new before the reset deadline"
        ),
        outcome => panic!("reset bypassed its accepted callback: {outcome:?}"),
    }
    let store = &scope.state.acp_event_store;
    let session_id = client.id.clone();
    let native_terminals = || store.replay_from(&session_id, 0).unwrap()
        .into_iter().filter(|stored| {
            matches!(stored.event.as_ref(), Event::Stopped { .. })
                && stored.metadata.native_origin.is_some()
                && stored.metadata.native_prompt_id.is_some()
        }).map(|stored| (stored.metadata.native_origin, stored.metadata.native_prompt_id))
        .collect::<Vec<_>>();
    let terminals_before = native_terminals();
    assert_eq!(terminals_before.len(), 1, "the actual first prompt owns one Native terminal");
    let (respond_to, submitted) = oneshot::channel();
    client.actual().test_command_sender().send(ClientCmd::ForceStop {
        expect: None,
        respond_to,
    }).await.unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(3), submitted)
        .await.unwrap().unwrap().unwrap();
    assert!(matches!(outcome, crate::acp::acp_client::commands::ForceStopOutcome::Idle));
    client.cancel_prompt(None).await.unwrap();
    // Force stop and a later Cancel must reach Native transport without
    // inventing a second private terminal. Flush commands, not events.
    let (done, flushed) = tokio::sync::oneshot::channel();
    client.actual().test_command_sender().send(ClientCmd::FlushForTest(done)).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), flushed)
            .await
            .unwrap()
            .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
            let wire = std::fs::read_to_string(&capture).unwrap();
            let requests: Vec<serde_json::Value> = wire
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            if requests
                .iter()
                .filter(|request| request["method"] == "session/cancel")
                .count()
                == 2
            {
                assert_eq!(
                    requests
                        .iter()
                        .filter(|request| request["method"] == "session/new")
                        .count(),
                    1
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "stop never reached native transport: {wire}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    client.shutdown().await.unwrap();
    let failed_before_write = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut failed = false;
            while let Some(event) = client.next_event().await {
                match event {
                    Event::PromptRuntimeError { message, .. } => {
                        assert_eq!(message, callback_deadline);
                        failed = true;
                    }
                    Event::AgentStartupError { .. } => {
                        panic!("retiring the accepted callback must not create a startup failure: {event:?}");
                    }
                    _ => {}
                }
            }
            failed
        })
        .await
        .unwrap();
    assert!(failed_before_write, "the native task must report the callback deadline");
    let terminals_after = native_terminals();
    assert_eq!(terminals_after, terminals_before,
            "ForceStop/shutdown may own host terminals; Cancel cannot duplicate the original Native terminal");
    })).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unavailable_resume_stays_durably_blocked_without_replacement() {
        Box::pin(crate::server::managed::with_managed(|scope| Box::pin(async move {
    use crate::acp::transcript::{TranscriptModel, TranscriptRowKind};
    for (name, stored, load_capable, load_fails, new_fails, fork) in [
            ("unavailable", true, false, false, false, false),
            ("initial", false, false, false, false, false),
            ("loaded", true, true, false, false, false),
            ("load_failed", true, true, true, false, false),
            ("initial_new_failed", false, false, false, true, false),
            ("unavailable_new_failed", true, false, false, true, false),
            ("load_and_new_failed", true, true, true, true, false),
            ("fork_unsupported", true, false, false, false, true),
            ("fork_unsupported_load_failed", true, true, true, false, true),
        ] {
            let tmp = scope.tempdir();
            let script = tmp.path().join("resume-agent.sh");
            let capture = tmp.path().join("resume-capture.ndjson");
            let error = r#""error":{"code":-32603,"message":"fixture refused establishment"}"#;
            let new_ok = r#""result":{"sessionId":"replacement-session"}"#;
            let script_body = r#"#!/bin/sh
    while IFS= read -r line; do
      printf '%s\n' "$line" >> '__CAPTURE__'
      id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
      case $line in
            *'"method":"initialize"'*)
              printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":__LOAD_CAPABLE__}}}\n' "$id" ;;
            *'"method":"session/load"'*)
              printf '{"jsonrpc":"2.0","id":%s,__LOAD_REPLY__}\n' "$id" ;;
            *'"method":"session/new"'*)
              printf '{"jsonrpc":"2.0","id":%s,__NEW_REPLY__}\n' "$id" ;;
            *'"method":"session/prompt"'*)
              printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
      esac
    done
    "#
            .replace("__CAPTURE__", capture.to_str().unwrap())
            .replace("__LOAD_CAPABLE__", &load_capable.to_string())
            .replace("__LOAD_REPLY__", if load_fails { error } else { r#""result":{}"# })
            .replace("__NEW_REPLY__", if new_fails { error } else { new_ok });
            std::fs::write(&script, script_body).unwrap();
            let mut config = reset_fake_spawn_config(&script, tmp.path());
            if fork {
                config.agent_key = "claude".into();
                config.tool = "claude".into();
            }
            let mut selected_source = None;
            let mut client = if stored || fork {
                let (original_script, _) = FakeAgent::default().write(tmp.path());
                let mut original_config = reset_fake_spawn_config(&original_script, tmp.path());
                original_config.agent_key = config.agent_key.clone();
                original_config.tool = config.tool.clone();
                let mut original = scope.spawn(original_config, format!("{name}-original")).await.unwrap();
                original.ready().await;
                use axum::response::IntoResponse;
                let response = crate::server::api::acp_prompt(
                    axum::extract::State(original.app_state()),
                    axum::extract::Path(original.id.clone()),
                    axum::http::HeaderMap::new(),
                    Ok(axum::Json(crate::acp::protocol::PromptRequest {
                        text: "prior user turn".into(),
                        attachments: Vec::new(),
                        prompt_id: None,
                        no_revive: false,
                        queued_prompt_id: None,
                        recovery_expected: None,
                    })),
                )
                .await
                .into_response();
                assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
                identity_events_until_stop(&mut original).await;
                selected_source = Some(original.selected_native_session());
                if fork {
                    Box::pin(scope.fork_after(original, config, name)).await
                } else {
                    Box::pin(scope.retained_after(original, config, name)).await
                }
            } else {
                scope.spawn(config, name).await.unwrap()
            };
            let succeeds = !new_fails && !fork && (!stored || (load_capable && !load_fails));
            let mut events = events_until(&mut client, |event| matches!(
                event, Event::AcpSessionAssigned { .. } | Event::AgentStartupError { .. }
            )).await;
            if succeeds {
                client.ready().await;
                client.send_prompt("continue", &[]).await.unwrap();
                events.extend(identity_events_until_stop(&mut client).await);
            } else {
                assert!(client.send_prompt("do not replace a blocked conversation", &[]).await.is_err());
                let rows = crate::session::Storage::open_unwatched("test").unwrap()
                    .load_instances_complete().unwrap();
                let row = rows.iter().find(|row| row.id == client.id).unwrap();
                assert!(matches!(&row.acp_establishment,
                    Some(crate::acp::establishment::AcpEstablishment::Blocked { .. })),
                    "{name}: the actual durable postimage is {:?}", row.acp_establishment);
                if stored && !fork {
                    assert_eq!(
                        row.selected_acp_target().unwrap(),
                        crate::acp::establishment::EstablishmentTarget::Load {
                            session_id: selected_source.clone().unwrap(),
                            import: false,
                        },
                        "{name}: failed resume must retain the exact durable Load target"
                    );
                }
            }
            let position = |pred: fn(&Event) -> bool| events.iter().position(pred);
            let assignment = position(|e| matches!(e, Event::AcpSessionAssigned { .. }));
            assert_eq!(assignment.is_some(), succeeds, "{name}");
            assert_eq!(
                position(|event| matches!(event, Event::AgentStartupError { .. })).is_some(),
                !succeeds, "{name}"
            );
            assert_eq!(position(|event| matches!(event, Event::Stopped { .. })).is_some(), succeeds, "{name}");
            assert!(!events.iter().any(|event| matches!(event, Event::SessionContextReset { .. } | Event::SessionCleared)), "{name}");

            let mut transcript = TranscriptModel::new();
            for stored in scope.state.acp_event_store.replay_from(&client.id, 0).unwrap() {
                transcript.apply_recorded_event(stored.seq,stored.event.as_ref(),None,&stored.metadata);
            }
            let rows = transcript.rows();
            let dividers = rows
                .iter()
                .filter(|row| row.kind == TranscriptRowKind::ContextReset)
                .count();
            assert_eq!(dividers, 0, "{name}");
            if stored && !fork {
                for text in ["prior user turn", "working"] {
                    assert!(rows.iter().any(|row| row.text.contains(text)), "{name}: {text}");
                }
            }

            let requests: Vec<serde_json::Value> = std::fs::read_to_string(capture)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let loads: Vec<_> = requests
                .iter()
                .filter(|r| r["method"] == "session/load")
                .collect();
            assert_eq!(loads.len(), usize::from(stored && !fork && load_capable), "{name}");
            if let Some(load) = loads.first() {
                assert_eq!(load["params"]["sessionId"].as_str(), selected_source.as_deref(), "{name}");
            }
            let news = requests
                .iter()
                .filter(|r| r["method"] == "session/new")
                .count();
            assert_eq!(news, usize::from(!stored && !fork), "{name}");
            assert!(!requests.iter().any(|request| request["method"] == "session/fork"), "{name}");
            client.shutdown().await.unwrap();
            scope.finish_conversation_case().await;
        } }))).await;
    }

    /// The deadline starts before enqueueing, so an expired command never
    /// sends the stateful session/new, and the loop keeps serving commands.
    #[tokio::test]
    async fn expired_reset_deadline_does_not_send_session_new() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let _env = crate::session::test_support::EnvGuard::read_lock();
                let tmp = scope.tempdir();
                let (client, capture) = FakeAgent::default()
                    .spawn(scope, tmp.path(), "reset-expired", None)
                    .await;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                let proposal = client.prepare_reset(deadline).await;
                let expired = tokio::time::Instant::now();
                let outcome = client
                    .actual()
                    .reset_session("/new", proposal, expired, expired + Duration::from_secs(4))
                    .await;
                assert!(
                    matches!(outcome, Err(crate::acp::acp_client::AcpError::RegistryBusy)),
                    "an expired proposal must fail before queue admission: {outcome:?}"
                );
                assert_eq!(requests(&capture, "session/new"), 1);
                let valid = reset_with_deadline(
                    &client,
                    tokio::time::Instant::now() + Duration::from_secs(2),
                )
                .await;
                assert!(
                    matches!(valid, ResetSessionOutcome::Reset { .. }),
                    "{valid:?}"
                );
                client
                    .shutdown()
                    .await
                    .expect("shut down the fixture client");
            })
        })
        .await;
    }

    /// Reset must not reattribute pending tools or background work to a new conversation.
    #[tokio::test]
    #[serial_test::serial]
    async fn reset_between_prompts_with_open_work_is_refused() {
        crate::server::managed::with_managed(|scope| Box::pin(async move {
    for kind in ["tool", "agent", "task"] {
        let dir = scope.tempdir();
        let native_id = uuid::Uuid::new_v4().to_string();
        let mut new_seen = false;
        let (observe, observed) = oneshot::channel();
        scope.configure_sdk(crate::acp::acp_client::SdkTestOptions {
            tracking: Some(observe), ..Default::default()
        });
        let agent_key = if kind == "agent" { "gemini" } else { "claude" };
        let (config, peer) = scope.native_peer(dir.path().into(), agent_key, agent_key, move |request| {
            let id = request.get("id")?;
            Some(match request["method"].as_str().unwrap() {
                "initialize" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1,"agentCapabilities":{}}}),
                "session/new" => {
                    assert!(!new_seen, "busy reset cannot issue another Native New");
                    new_seen = true;
                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":native_id}})
                }
                "session/prompt" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}}),
                "session/cancel" => return None,
                other => panic!("unexpected Native input: {other}"),
            })
        });
        let mut client = scope.spawn(config, format!("reset-open-{kind}")).await.unwrap();
        client.ready().await;
        let tracking = tokio::time::timeout(Duration::from_secs(10), observed).await
            .expect("the actual SDK exposes its existing resource trackers").unwrap();
        let selected = client.selected_native_session();
        let actual = client.actual();
        let project = if kind == "task" {
            let store = actual.native_store.as_ref()
                .filter(|store| store.agent == "claude" && store.filesystem == "host")
                .and_then(|store| store.stores.first()).expect("the actual Claude Bash namespace");
            store.join("projects").join(crate::session::capture::encode_claude_project_path(&dir.path().to_string_lossy()))
        } else {
            dir.path().to_path_buf()
        };
        std::fs::create_dir_all(project.join("subagents")).unwrap();
        if kind == "task" {
            std::fs::write(project.join(format!("{selected}.jsonl")), "").unwrap();
        }
        let transcript = project.join("subagents/between-prompt-agent.jsonl");
        std::fs::write(&transcript, "").unwrap();
        let (update, is_started): (serde_json::Value, fn(&Event) -> bool) = match kind {
            "tool" => (
                serde_json::json!({
                    "sessionUpdate":"tool_call","toolCallId":"between-prompt-tool",
                    "title":"long-running tool","kind":"other","status":"in_progress","rawInput":{}
                }),
                |event| matches!(event, Event::ToolCallStarted { tool_call } if tool_call.id == "between-prompt-tool"),
            ),
            "agent" => (
                serde_json::json!({
                    "sessionUpdate":"tool_call_update","toolCallId":"between-prompt-agent-tool",
                    "_meta":{"claudeCode":{"toolName":"Agent","toolResponse":{
                        "agentId":"between-prompt-agent","description":"keep working after the parent turn",
                        "prompt":"continue the delegated task","resolvedModel":"test-model",
                        "outputFile":transcript,"status":"async_launched"
                    }}}
                }),
                |event| matches!(event, Event::BackgroundAgentLaunched { agent_id, .. } if agent_id == "between-prompt-agent"),
            ),
            "task" => (
                serde_json::json!({
                    "sessionUpdate":"tool_call_update","toolCallId":"between-prompt-task-tool",
                    "_meta":{"claudeCode":{"toolName":"Bash","toolResponse":{"backgroundTaskId":"between-prompt-task"}}}
                }),
                |event| matches!(event, Event::BackgroundTaskStarted { task_id, .. } if task_id == "between-prompt-task"),
            ),
            _ => unreachable!(),
        };
        peer.send(serde_json::json!({
            "jsonrpc":"2.0","method":"session/update","params":{"sessionId":selected,"update":update}
        })).await;
        events_until(&mut client, is_started).await;
        if kind != "tool" {
            let history = scope.state.acp_event_store.replay_from(&client.id, 0).unwrap();
            let start = history.iter().find(|stored| is_started(stored.event.as_ref())).unwrap();
            assert!(start.metadata.resource_witness.is_some(),
                "{kind}: raw display alone cannot prove live Native resource custody");
        }
        client.send_prompt("finish a foreground turn without finishing the work", &[]).await.unwrap();
        identity_events_until_stop(&mut client).await;
        match kind {
            "agent" => assert!(!tracking.agents.is_empty(),
                "the genuine background agent remains open across the foreground terminal"),
            "task" => assert!(!tracking.tasks.is_empty(),
                "the genuine background task remains open across the foreground terminal"),
            "tool" => {}
            _ => unreachable!(),
        }

        let outcome = client.reset_session("/new").await.unwrap();
        assert!(
            matches!(&outcome, ResetSessionOutcome::Failed { message }
                if message.contains("agent work is still in flight")),
            "{outcome:?}"
        );
        let events = events_until(&mut client, |e| {
            matches!(e, Event::PromptRejected { .. } | Event::SessionCleared | Event::Stopped { .. })
        })
        .await;
        assert!(matches!(
            events.last(),
            Some(Event::PromptRejected { reason, text, .. }) if reason == "agent_busy" && text == "/new"
        ));
        assert_eq!(peer.requests().iter().filter(|method| method.as_str() == "session/new").count(), 1);
        client.shutdown().await.expect("shut down the fixture client");
    } })).await;
    }

    #[tokio::test]
    async fn retained_native_default_callbacks_finish_before_a_waiting_fresh() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let temp = scope.tempdir();
                let (script, capture) = FakeAgent {
                    hold_reset_config: true,
                    ..FakeAgent::default()
                }
                .write(temp.path());
                let written = temp.path().join("native-default-callback.txt");
                let callback = serde_json::json!({
                    "jsonrpc": "2.0", "id": "default-write",
                    "method": "fs/write_text_file",
                    "params": {
                        "sessionId": "sid-2", "path": written,
                        "content": "original default still owns native duration"
                    }
                });
                let source = std::fs::read_to_string(&script).unwrap();
                let gate = format!(
                    r#"        while [ -d "{dir}" ] && [ ! -f "$CAPTURE.callback-release" ]; do sleep 0.01; done
        printf '%s\n' '{callback}'
        while IFS= read -r reply; do
          printf '%s\n' "$reply" >> "$CAPTURE"
          case $reply in *'"id":"default-write"'*) break ;; esac
        done
        while [ -d "{dir}" ] && [ ! -f "$CAPTURE.config-release" ]; do sleep 0.01; done"#,
                    dir = temp.path().display(),
                    callback = callback.to_string().replace('\'', "'\"'\"'"),
                );
                let held = format!(
                    "        while [ -d \"{}\" ] && [ ! -f \"$CAPTURE.config-release\" ]; do sleep 0.01; done",
                    temp.path().display()
                );
                assert!(source.contains(&held));
                std::fs::write(&script, source.replace(&held, &gate)).unwrap();
                let mut config = reset_fake_spawn_config(&script, temp.path());
                config.default_effort = Some("high".into());
                let mut client = scope.spawn(config, "default-callback-fresh").await.unwrap();
                client.ready().await;
                let owner = client.connected_runner().unwrap();
                {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                let proposal = client.prepare_reset(deadline).await;
                let first = reset_with_proposal(&client, proposal, deadline);
                tokio::pin!(first);
                tokio::select! {
                    outcome = &mut first => panic!("default was not held: {outcome:?}"),
                    _ = wait_for_captured_requests(&capture, "session/set_config_option", 2) => {}
                }
                assert!(matches!(first.await, ResetSessionOutcome::Unknown { .. }));
                }

                {
                let (write_pending, writing) = oneshot::channel();
                *client.actual().test_connection_state().test_fresh_write_pending.lock().unwrap() =
                    Some(write_pending);
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                let proposal = client.prepare_reset(deadline).await;
                let second = reset_with_proposal(&client, proposal, deadline);
                tokio::pin!(second);
                tokio::select! {
                    outcome = &mut second => panic!("Fresh bypassed original duration: {outcome:?}"),
                    pending = writing => pending.unwrap(),
                }
                std::fs::write(capture.with_extension("ndjson.callback-release"), "release").unwrap();
                let response = loop {
                    let wire = std::fs::read_to_string(&capture).unwrap();
                    if let Some(response) = wire.lines()
                        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                        .find(|line| line["id"] == "default-write" && line.get("method").is_none())
                    {
                        break response;
                    }
                    tokio::select! {
                        outcome = &mut second => panic!("Fresh cancelled its original callback: {outcome:?}"),
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                    assert!(tokio::time::Instant::now() < deadline, "Native callback response missing");
                };
                assert!(response.get("result").is_some(), "{response}");
                assert_eq!(std::fs::read_to_string(&written).unwrap(),
                    "original default still owns native duration");
                assert_eq!(requests(&capture, "session/new"), 2);
                std::fs::write(capture.with_extension("ndjson.config-release"), "release").unwrap();
                assert!(matches!(second.await, ResetSessionOutcome::Reset { .. }));
                }
                client.ready().await;
                assert_eq!(client.selected_native_session(), "sid-3");
                assert_eq!(client.connected_runner(), Some(owner));
                client.send_prompt("after the original callback settled", &[]).await.unwrap();
                events_until(&mut client, |event| {
                    matches!(event, Event::AgentMessageChunk { text, .. } if text == "working")
                }).await;
                identity_events_until_stop(&mut client).await;
                assert_eq!(requests(&capture, "session/new"), 3);
                assert_eq!(requests(&capture, "session/prompt"), 1);
                client.shutdown().await.expect("shut down the fixture client");
            })
        }).await;
    }

    /// Caller deadlines release command handling, not original establishment
    /// custody. A late Native New may settle, but cannot trigger a retry.
    #[tokio::test]
    #[serial_test::serial]
    async fn stalled_reset_request_releases_the_connection_loop() {
        crate::server::managed::with_managed(|scope| Box::pin(async move { let _env = crate::session::test_support::EnvGuard::read_lock();
    for hold_new in [true, false] {
        let tmp = scope.tempdir();
        let agent = FakeAgent {
            hold_reset_new: hold_new,
            hold_reset_config: !hold_new,
            ..FakeAgent::default()
        };
        let effort = (!hold_new).then_some("high");
        let (mut client, capture) = agent.spawn(scope, tmp.path(), "reset-timeout", effort).await;
        let owner = client.connected_runner().unwrap();
        let (method, release) = if hold_new {
            ("session/new", "new-release")
        } else {
            ("session/set_config_option", "config-release")
        };

        let first = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            let proposal = client.prepare_reset(deadline).await;
            let first = reset_with_proposal(&client, proposal, deadline);
            tokio::pin!(first);
            tokio::select! {
                outcome = &mut first => panic!("reset finished before the RPC was held: {outcome:?}"),
                _ = wait_for_captured_requests(&capture, method, 2) => {}
            }
            first.await
        };
        assert!(matches!(&first, ResetSessionOutcome::Unknown { .. }), "{first:?}");

        if hold_new {
            assert!(client.send_prompt("cannot replace a pending original", &[]).await.is_err());
            assert_eq!(requests(&capture, "session/new"), 2);
        }
        std::fs::write(
            tmp.path().join(format!("capture.ndjson.{release}")),
            "release",
        ).unwrap();
        let settled = events_until(&mut client, |event| {
            matches!(event, Event::Stopped { reason, .. } if reason == "session_reset")
        }).await;
        assert!(settled.iter().any(|event| matches!(event, Event::SessionCleared)));
        client.ready().await;
        assert_eq!(client.selected_native_session(), "sid-2");
        assert_eq!(client.connected_runner(), Some(owner));
        client.send_prompt("after original settlement", &[]).await.unwrap();
        identity_events_until_stop(&mut client).await;
        let wire = std::fs::read_to_string(&capture).unwrap();
        let requests: Vec<serde_json::Value> = wire
            .lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let news: Vec<_> = requests.iter()
            .filter(|request| request["method"] == "session/new").collect();
        assert_eq!(news.len(), 2, "caller timeout cannot issue a replacement New: {wire}");
        assert!(!requests.iter().any(|request| request["method"] == "$/cancel_request"
            && request["params"]["requestId"] == news[1]["id"]),
            "caller timeout cannot cancel original establishment: {wire}");
        let prompt = requests.iter().find(|request| request["method"] == "session/prompt").unwrap();
        assert_eq!(prompt["params"]["sessionId"], client.selected_native_session());
        client.shutdown().await.expect("shut down the fixture client");
        scope.finish_conversation_case().await;
    } })).await;
    }

    /// #2979: a clear on a profile without a native reset opens a fresh
    /// session on the live worker, emits the ordered boundary events,
    /// re-applies the configured effort, and never forwards the alias text.
    #[tokio::test]
    async fn codex_clear_drives_fresh_session_new_on_live_worker() {
        crate::server::managed::with_managed(|scope| Box::pin(async move { let _env = crate::session::test_support::EnvGuard::read_lock();
    let tmp = scope.tempdir();
    let (mut client, capture) = FakeAgent::default().spawn(scope, tmp.path(), "reset-2979", Some("high"))
        .await;

    let outcome = client.reset_session("/new").await.unwrap();
    assert!(
        matches!(&outcome, ResetSessionOutcome::Reset { new_acp_session_id } if new_acp_session_id == "sid-2"),
        "{outcome:?}"
    );
    let events = events_until(&mut client, |e| matches!(e, Event::Stopped { .. })).await;
    let position = |pred: &dyn Fn(&Event) -> bool| events.iter().position(pred).unwrap();
    let cleared = position(&|e| matches!(e, Event::SessionCleared));
    let reset = position(&|e| matches!(e, Event::SessionContextReset { .. }));
    let assigned = position(
        &|e| matches!(e, Event::AcpSessionAssigned { acp_session_id, .. } if acp_session_id == "sid-2"),
    );
    assert!(cleared < reset && reset < assigned, "{events:?}");
    assert!(
        matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason == "session_reset")
    );

    client.send_prompt("hello", &[]).await.unwrap();
    events_until(&mut client, |e| matches!(e, Event::Stopped { .. })).await;

    let wire = std::fs::read_to_string(&capture).unwrap();
    assert_eq!(requests(&capture, "session/new"), 2, "{wire}");
    assert!(!wire.contains("\"text\":\"/new\""), "{wire}");
    assert!(wire.contains("\"sessionId\":\"sid-2\""), "{wire}");
    assert_eq!(requests(&capture, "session/set_config_option"), 2, "{wire}");
    assert_eq!(wire.matches("\"value\":\"high\"").count(), 2, "{wire}");
    client.shutdown().await.expect("shut down the fixture client"); })).await;
    }

    /// #2979: resetting under an in-flight turn would orphan it, so it is
    /// refused with a retryable `PromptRejected` and no `SessionCleared`.
    #[tokio::test]
    #[serial_test::serial]
    async fn reset_during_in_flight_prompt_is_refused_with_prompt_rejected() {
        crate::server::managed::with_managed(|scope| Box::pin(async move { let _env = crate::session::test_support::EnvGuard::read_lock();
    let tmp = scope.tempdir();
    let agent = FakeAgent {
        hold_prompt: true,
        ..FakeAgent::default()
    };
    let (mut client, capture) = agent.spawn(scope, tmp.path(), "reset-busy-2979", None).await;
    client.send_prompt("hello", &[]).await.unwrap();
    // The chunk proves the task is inside the in-flight select.
    events_until(&mut client, |e| {
        matches!(e, Event::AgentMessageChunk { .. })
    })
    .await;

    let outcome = client.reset_session("/new").await.unwrap();
    assert!(
        matches!(&outcome, ResetSessionOutcome::Failed { message } if message.contains("turn is in flight")),
        "{outcome:?}"
    );
    let rejected =
        events_until(&mut client, |e| matches!(e, Event::PromptRejected { .. })).await;
    assert!(matches!(
        rejected.last(),
        Some(Event::PromptRejected { reason, text, .. }) if reason == "agent_busy" && text == "/new"
    ));
    std::fs::write(tmp.path().join("capture.ndjson.prompt-release"), "release").unwrap();
    let rest = events_until(&mut client, |e| matches!(e, Event::Stopped { .. })).await;
    assert!(!rejected
        .iter()
        .chain(&rest)
        .any(|e| matches!(e, Event::SessionCleared)));
    assert_eq!(requests(&capture, "session/new"), 1);
    client.shutdown().await.expect("shut down the fixture client"); })).await;
    }
}
mod test_helpers {
    use crate::acp::acp_client::SdkTestOptions;
    #[cfg(unix)]
    async fn original_decision_snapshot(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        nonce: &crate::acp::approvals::Nonce,
        ready: bool,
        case: (bool, bool, bool, bool),
    ) -> serde_json::Value {
        use futures_util::StreamExt;
        let mut last_snapshot = None;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let message = socket
                .next()
                .await
                .expect("the canonical websocket must not close")
                .expect("the canonical websocket remains valid");
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                if frame["kind"] != "reduced_state" {
                    continue;
                }
                if !ready {
                    assert_eq!(
                        frame["state"]["connection_ready"], false,
                        "Original cards must not grant main-input readiness before Applied"
                    );
                }
                if frame["state"]["connection_ready"] == ready
                    && frame["state"]["original_decision_nonces"]
                        .as_array()
                        .is_some_and(|nonces| nonces.contains(&serde_json::json!(nonce)))
                {
                    return frame;
                }
                last_snapshot = Some(frame);
            }
        }
    })
    .await
    .unwrap_or_else(|error| panic!(
        "Original capability missing: ready={ready}, case(load,permission,result_before_decision,retire_pending)={case:?}, last_snapshot={last_snapshot:?}: {error}"
    ))
    }

    #[cfg(unix)]
    async fn resolve_original_decision_http(
        state: std::sync::Arc<crate::server::AppState>,
        id: &str,
        nonce: &crate::acp::approvals::Nonce,
        permission: bool,
    ) -> axum::response::Response {
        use axum::extract::{Path, State};
        use axum::response::IntoResponse;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            if permission {
                crate::server::api::resolve_approval(
                    State(state),
                    Path((id.to_owned(), nonce.0.clone())),
                    Ok(axum::Json(crate::acp::protocol::ResolveApprovalRequest {
                        decision: crate::acp::protocol::ApprovalDecisionWire::Allow,
                        option_id: Some("allow".into()),
                    })),
                )
                .await
                .into_response()
            } else {
                crate::server::api::resolve_elicitation(
                    State(state),
                    Path((id.to_owned(), nonce.0.clone())),
                    None,
                    None,
                    Ok(axum::Json(
                        serde_json::from_value(serde_json::json!({"action":"decline"})).unwrap(),
                    )),
                )
                .await
                .into_response()
            }
        })
        .await
        .expect("answering an Original nonce must not await worker readiness or its Native result")
    }

    #[cfg(unix)]
    fn make_worker_record_unreadable(id: &str) -> impl Drop {
        use crate::process::worker_registry;
        use std::{fs, path::PathBuf};

        struct RestoreRecord {
            path: PathBuf,
            backup: PathBuf,
        }

        impl Drop for RestoreRecord {
            fn drop(&mut self) {
                let result = fs::remove_dir(&self.path);
                let restored = fs::rename(&self.backup, &self.path);
                if !std::thread::panicking() {
                    result.expect("remove the unreadable registry fixture");
                    restored.expect("restore the live registry record");
                }
            }
        }

        let _registry = worker_registry::acquire_registry_lock(id).unwrap();
        let path = worker_registry::record_path(id).unwrap();
        let backup = path.with_extension("callback-test-backup");
        assert!(!backup.exists());
        fs::rename(&path, &backup).unwrap();
        let restore = RestoreRecord { path, backup };
        fs::create_dir(&restore.path).unwrap();
        restore
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn original_url_callback_revalidates_lock_waits_and_presend_retirement() {
        use crate::acp::acp_client::pending::forward_elicitation_callback;
        use crate::acp::acp_client::{AcpError, ElicitationCallbackError};
        use crate::acp::approvals::Nonce;
        use crate::acp::state::Event;
        use std::time::Duration;

        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                for case in [
                    "sandbox", "lifecycle-release", "registry-release", "publication-replaced",
                    "lock-revoked", "presend-remove", "presend-revoke", "presend-registry-io",
                    "postdelivery-registry-release", "postdelivery-registry-revoke", "postdelivery-registry-io",
                    "postdelivery-publication-replaced", "postdelivery-map-remove",
                ] {
                    let _diag = crate::test_diag::on_panic("managed Original URL callback", || {
                        format!("case: {case}")
                    });
                    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                    probe.set_nonblocking(true).unwrap();
                    let listener = tokio::net::TcpListener::from_std(probe.try_clone().unwrap()).unwrap();
                    let assert_no_connection = || match probe.accept() {
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
                        other => panic!("{case}: expected no connection, got {other:?}"),
                    };
                    let redirect = format!("http://{}/callback", listener.local_addr().unwrap());
                    let mut authorization = reqwest::Url::parse("https://identity.example/authorize").unwrap();
                    authorization.query_pairs_mut()
                        .append_pair("redirect_uri", &redirect)
                        .append_pair("state", "synthetic");
                    let callback_url = format!("{redirect}?state=synthetic&code=synthetic");
                    let directory = scope.tempdir();
                    let (entered, mut lifecycle_requests) = tokio::sync::mpsc::unbounded_channel();
                    let (config, mut peer) = scope.native_peer(
                        directory.path().into(), "gemini", "gemini", move |request| {
                            let id = request.get("id")?;
                            match request["method"].as_str()? {
                                "initialize" => Some(serde_json::json!({
                                    "jsonrpc":"2.0","id":id,"result":{"protocolVersion":1}
                                })),
                                "session/new" => { entered.send(request.clone()).unwrap(); None },
                                "session/cancel" => None,
                                method => panic!("unexpected callback Native request: {method}"),
                            }
                        },
                    );
                    let mut client = Box::pin(scope.spawn(config, "original-url-callback")).await.unwrap();
                    let actual = client.actual();
                    let lifecycle_request = tokio::time::timeout(Duration::from_secs(10), lifecycle_requests.recv())
                        .await.unwrap().unwrap();
                    let native_sid = uuid::Uuid::new_v4().to_string();
                    let send_url_request = |id: &'static str| {
                        use agent_client_protocol::v1::schema::{CreateElicitationRequest, ElicitationSessionScope, ElicitationUrlMode};
                        serde_json::json!({
                            "jsonrpc":"2.0","id":id,"method":"elicitation/create",
                            "params": CreateElicitationRequest::new(
                                ElicitationUrlMode::new(ElicitationSessionScope::new(native_sid.clone()), id, authorization.as_str()),
                                "Sign in",
                            ),
                        })
                    };
                    if case == "sandbox" {
                        actual.test_control().ingress.test_capture_sandbox_destination();
                    }
                    peer.send(send_url_request("original-url")).await;
                    let nonce: Nonce = tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            match client.next_event().await.unwrap() {
                                Event::ElicitationRequested { elicitation } => break elicitation.nonce,
                                Event::AgentStartupError { message, .. } => panic!("{message}"),
                                _ => {},
                            }
                        }
                    }).await.unwrap();
                    let responders = actual.test_pending_responders();
                    let (publication, responder_identity) = {
                        let pending = responders.lock().await;
                        let responder = pending.get(&nonce).unwrap();
                        assert!(responder.is_live());
                        (responder.publication.clone().unwrap(), responder.test_elicitation_identity())
                    };
                    assert!(publication.is_original());
                    assert!(publication.published_at(u64::MAX));
                    assert_eq!(publication.metadata().scope, crate::acp::event_sender::EventScope::HistoryOnly);
                    let assert_parked = || async {
                        let pending = responders.lock().await;
                        let responder = pending.get(&nonce).expect("the Original responder must remain parked");
                        assert!(responder.is_live(), "{case}: the Native request must still be awaiting a reply");
                        assert!(std::sync::Arc::ptr_eq(&publication, responder.publication.as_ref().unwrap()));
                        assert!(std::sync::Arc::ptr_eq(&responder_identity, &responder.test_elicitation_identity()));
                    };
                    let mut replacement = if case.ends_with("publication-replaced") {
                        peer.send(send_url_request("replacement-url")).await;
                        let replacement_nonce = tokio::time::timeout(Duration::from_secs(10), async {
                            loop {
                                if let Event::ElicitationRequested { elicitation } = client.next_event().await.unwrap() {
                                    break elicitation.nonce;
                                }
                            }
                        }).await.unwrap();
                        Some(responders.lock().await.get(&replacement_nonce).unwrap().publication.clone().unwrap())
                    } else { None };
                    let attempt = actual.establishment_projection().unwrap().attempt().unwrap();
                    let storage = crate::session::Storage::open_reference(&attempt.profile).unwrap();
                    let lifecycle_lock = if matches!(case, "lifecycle-release" | "publication-replaced" | "lock-revoked") {
                        Some(storage.acquire_instance_lifecycle_lock(&client.id).unwrap())
                    } else { None };
                    let registry_lock = if case == "registry-release" {
                        Some(crate::process::worker_registry::acquire_registry_lock(&client.id).unwrap())
                    } else { None };
                    let (gate_entered_tx, gate_entered) = tokio::sync::oneshot::channel();
                    let (release, released) = tokio::sync::oneshot::channel();
                    let (after_delivery, resolution_gate) = if case.starts_with("postdelivery-") {
                        let (entered_tx, entered) = tokio::sync::oneshot::channel();
                        let (resume, resumed) = tokio::sync::oneshot::channel();
                        (Some((entered_tx, resumed)), Some((entered, resume)))
                    } else { (None, None) };
                    let delivery = actual.test_forward_elicitation_callback(
                        nonce.clone(), &callback_url, (gate_entered_tx, released), after_delivery,
                    );
                    tokio::pin!(delivery);
                    if lifecycle_lock.is_some() || registry_lock.is_some() {
                        assert!(futures_util::poll!(delivery.as_mut()).is_pending(),
                            "Original callback admission must wait for {case}");
                        let mut pending = responders.try_lock().expect("lock waits release the global responder map");
                        assert!(std::sync::Arc::ptr_eq(&publication, pending.get(&nonce).unwrap().publication.as_ref().unwrap()));
                        if let Some(replacement) = replacement.take() {
                            pending.get_mut(&nonce).unwrap().publication = Some(replacement);
                        }
                        drop(pending);
                        if case == "lock-revoked" {
                            actual.test_control().ingress.revoke_requests();
                        }
                    }
                    drop(lifecycle_lock);
                    drop(registry_lock);
                    if case == "sandbox" {
                        assert!(actual.establishment_projection().unwrap().applied().is_none());
                        release.send(()).unwrap();
                        let result = tokio::time::timeout(Duration::from_secs(10), delivery).await.unwrap();
                        assert!(matches!(result, Err(AcpError::ElicitationCallback(ElicitationCallbackError::Sandbox))), "{case}: {result:?}");
                        assert_parked().await;
                        assert_no_connection();
                    } else if matches!(case, "publication-replaced" | "lock-revoked") {
                        let result = tokio::time::timeout(Duration::from_secs(10), delivery).await.unwrap();
                        assert!(matches!(result, Err(AcpError::UnknownNonce)), "{case}: {result:?}");
                        assert!(futures_util::poll!(Box::pin(listener.accept())).is_pending(), "{case} transmitted a stale callback");
                        drop(release);
                    } else {
                        tokio::time::timeout(Duration::from_secs(10), async {
                            tokio::select! {
                                result = &mut delivery => panic!("{case} bypassed admission: {result:?}"),
                                result = gate_entered => result.unwrap(),
                            }
                        }).await.unwrap();
                        assert!(actual.establishment_projection().unwrap().applied().is_none(),
                            "Original callback admission must not grant Current");
                        assert!(client.send_prompt("Original is not Current", &[]).await.is_err());
                        if case == "presend-remove" {
                            drop(responders.lock().await.remove(&nonce).unwrap());
                        } else if case == "presend-revoke" {
                            actual.test_control().ingress.revoke_requests();
                        }
                        let presend_fault = (case == "presend-registry-io")
                            .then(|| make_worker_record_unreadable(&client.id));
                        release.send(()).unwrap();
                        if matches!(case, "presend-remove" | "presend-revoke") {
                            let result = tokio::time::timeout(Duration::from_secs(10), delivery).await.unwrap();
                            assert!(matches!(result, Err(AcpError::UnknownNonce)), "{case}: {result:?}");
                            assert!(futures_util::poll!(Box::pin(listener.accept())).is_pending(),
                                "{case} must prevent even a TCP connection after admission");
                        } else {
                            let serve = async {
                                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                                let (mut socket, _) = listener.accept().await.unwrap();
                                let mut request = Vec::new();
                                while !request.ends_with(b"\r\n\r\n") {
                                    request.push(socket.read_u8().await.unwrap());
                                    assert!(request.len() < 8192);
                                }
                                assert!(request.starts_with(b"GET /callback?state=synthetic&code=synthetic HTTP/1.1\r\n"));
                                socket.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await.unwrap();
                            };
                            let result = if let Some(fault) = presend_fault {
                                let result = tokio::time::timeout(Duration::from_secs(10), delivery).await.unwrap();
                                assert!(matches!(result, Err(AcpError::ElicitationCallback(ElicitationCallbackError::Failed))), "{case}: {result:?}");
                                assert_parked().await;
                                assert_no_connection();
                                drop(fault);
                                let retry = forward_elicitation_callback(&responders, nonce.clone(), &callback_url, &[]);
                                let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                                    tokio::join!(retry, serve)
                                }).await.unwrap();
                                result
                            } else if let Some((entered, resume)) = resolution_gate {
                                tokio::time::timeout(Duration::from_secs(10), async {
                                    tokio::select! {
                                        result = &mut delivery => panic!("{case} bypassed the post-delivery gate: {result:?}"),
                                        ((), entered) = async { tokio::join!(serve, entered) } => entered.unwrap(),
                                    }
                                }).await.unwrap();
                                if let Some(replacement) = replacement.take() {
                                    responders.lock().await.get_mut(&nonce).unwrap().publication = Some(replacement);
                                    resume.send(()).unwrap();
                                    tokio::time::timeout(Duration::from_secs(10), delivery).await.unwrap()
                                } else if case == "postdelivery-registry-io" {
                                    let fault = make_worker_record_unreadable(&client.id);
                                    resume.send(()).unwrap();
                                    let result = tokio::time::timeout(Duration::from_secs(10), delivery).await.unwrap();
                                    drop(fault);
                                    result
                                } else if case == "postdelivery-map-remove" {
                                    let mut pending = responders.lock().await;
                                    resume.send(()).unwrap();
                                    assert!(futures_util::poll!(delivery.as_mut()).is_pending());
                                    drop(pending.remove(&nonce).unwrap());
                                    let std::task::Poll::Ready(result) = futures_util::poll!(delivery.as_mut()) else {
                                        panic!("removal must cancel settlement before the responder map is unlocked");
                                    };
                                    result
                                } else {
                                    let registry = crate::process::worker_registry::try_registry_lock(&client.id)
                                        .unwrap().expect("HTTP delivery must not hold Native registry custody");
                                    resume.send(()).unwrap();
                                    // The HTTP response has been read and the gate released. This
                                    // poll reaches real final registry contention before revocation.
                                    assert!(futures_util::poll!(delivery.as_mut()).is_pending(),
                                        "{case}: successful HTTP must still wait for final custody");
                                    assert!(responders.try_lock().expect("final registry wait must release the responder map").contains_key(&nonce));
                                    if case == "postdelivery-registry-revoke" {
                                        actual.test_control().ingress.revoke_requests();
                                        let result = tokio::time::timeout(Duration::from_secs(10), delivery)
                                            .await.expect("revocation must stop final resolution without unlocking the registry");
                                        drop(registry);
                                        result
                                    } else {
                                        drop(registry);
                                        tokio::time::timeout(Duration::from_secs(10), delivery).await.unwrap()
                                    }
                                }
                            } else {
                                let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                                    tokio::join!(delivery, serve)
                                }).await.unwrap();
                                result
                            };
                            if case == "postdelivery-registry-io" {
                                assert!(matches!(result, Err(AcpError::ElicitationCallback(ElicitationCallbackError::Failed))), "{case}: {result:?}");
                                assert_parked().await;
                            } else if matches!(case, "postdelivery-registry-revoke" | "postdelivery-publication-replaced" | "postdelivery-map-remove") {
                                assert!(matches!(result, Err(AcpError::UnknownNonce)), "{case}: {result:?}");
                                assert_eq!(responders.lock().await.contains_key(&nonce), case != "postdelivery-map-remove",
                                    "{case}: only explicit removal may consume the responder");
                            } else {
                                result.unwrap();
                                let reply = tokio::time::timeout(Duration::from_secs(10), peer.reply()).await.unwrap();
                                assert_eq!(reply["id"], "original-url");
                                assert_eq!(reply["result"]["action"], "accept");
                            }
                            assert_no_connection();
                            assert!(actual.establishment_projection().unwrap().applied().is_none());
                        }
                    }
                    peer.send(serde_json::json!({
                        "jsonrpc":"2.0","id":lifecycle_request["id"],"result":{"sessionId":native_sid}
                    })).await;
                    Box::pin(client.stop_and_forget()).await;
                    Box::pin(scope.finish_conversation_case()).await;
                }
            })
        }).await;
    }

    /// Original decisions belong to their captured constructor, not to a future
    /// Current session stamp. Exercise the real Native peer and HTTP responder.
    #[cfg(unix)]
    #[tokio::test]
    async fn original_human_decisions_cross_pending_and_applied_without_current_authority() {
        use crate::acp::event_sender::EventScope;
        use crate::acp::state::Event;
        use axum::extract::{Path, State};
        use axum::response::IntoResponse;
        use std::time::Duration;

        crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let router = axum::Router::new()
                .route("/{id}", axum::routing::get(crate::server::acp_ws::acp_ws))
                .with_state(scope.state.clone());
            let server = scope.spawn_helper(async move {
                axum::serve(listener, router).await.unwrap();
            });
            for (load, permission, result_before_decision, retire_pending, contend_consumption) in [
                (false, true, false, false, false), (false, true, true, false, false),
                (false, false, false, false, false), (false, false, true, false, false),
                (true, true, false, false, false), (true, true, true, false, false),
                (true, false, false, false, false), (true, false, true, false, false),
                (false, true, true, true, false), (true, false, true, true, false),
                (false, true, true, false, true), (true, false, false, false, true),
            ] {
                        let directory = scope.tempdir();
                        let selected = if load {
                            let selected = uuid::Uuid::new_v4().to_string();
                            let native_selected = selected.clone();
                            let (config, _peer) = scope.native_peer(
                                directory.path().into(), "gemini", "gemini", move |request| {
                                    let id = request.get("id")?;
                                    let result = match request["method"].as_str()? {
                                        "initialize" => serde_json::json!({
                                            "protocolVersion": 1, "agentCapabilities": {"loadSession": true}
                                        }),
                                        "session/new" => serde_json::json!({"sessionId": native_selected}),
                                        "session/cancel" => return None,
                                        method => panic!("unexpected priming Native request: {method}"),
                                    };
                                    Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
                                },
                            );
                            let original = Box::pin(scope.spawn(config, "original-human-prime")).await.unwrap();
                            original.ready().await;
                            assert_eq!(original.selected_native_session(), selected);
                            Some(original)
                        } else {
                            None
                        };
                        let native_sid = selected.as_ref().map(|client| client.selected_native_session())
                            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                        let expected_method = if load { "session/load" } else { "session/new" };
                        let (entered, mut lifecycle) = tokio::sync::mpsc::unbounded_channel();
                        let (config, mut peer) = scope.native_peer(
                            directory.path().into(), "gemini", "gemini", move |request| {
                                let id = request.get("id")?;
                                match request["method"].as_str()? {
                                    "initialize" => Some(serde_json::json!({
                                        "jsonrpc":"2.0","id":id,"result":{
                                            "protocolVersion":1,"agentCapabilities":{"loadSession":true}
                                        }
                                    })),
                                    method if method == expected_method => {
                                        entered.send(request.clone()).unwrap();
                                        None
                                    }
                                    "session/prompt" => Some(serde_json::json!({
                                        "jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}
                                    })),
                                    "session/cancel" => None,
                                    method => panic!("unexpected Original Native request: {method}"),
                                }
                            },
                        );
                        let mut client = if let Some(original) = selected {
                            Box::pin(scope.retained_after(original, config, "original-human-load")).await
                        } else {
                            Box::pin(scope.spawn(config, "original-human-new")).await.unwrap()
                        };
                        let actual = client.actual();
                        let owner = client.connected_runner().expect("the actual constructor's physical owner");
                        let request = tokio::time::timeout(Duration::from_secs(10), lifecycle.recv())
                            .await.expect("the genuine lifecycle request reaches Native")
                            .expect("the lifecycle observer must not close");
                        if load {
                            assert_eq!(request["params"]["sessionId"], native_sid);
                        }
                        let projection = actual.establishment_projection().unwrap();
                        assert!(projection.applied().is_none(), "the held Native result cannot already be Applied");
                        assert!(client.send_prompt("Pending is not main-input authority", &[]).await.is_err());
                        let (mut socket, _) = tokio_tungstenite::connect_async(
                            format!("ws://{address}/{}?frames=0&protocol={}", client.id, crate::daemon::RUNTIME_PROTOCOL_VERSION),
                        ).await.expect("the real canonical websocket connects before the Original callback");
                        let revoked_listener = if retire_pending && !permission {
                            Some(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap())
                        } else { None };
                        let revoked_callback = revoked_listener.as_ref().map(|listener|
                            format!("http://{}/callback?state=synthetic&code=synthetic", listener.local_addr().unwrap()));
                        let (method, params) = if permission {
                            ("session/request_permission", serde_json::json!({
                                "sessionId":native_sid,
                                "toolCall":{"toolCallId":"original-human-tool","title":"Original needs a human"},
                                "options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]
                            }))
                        } else if let Some(listener) = &revoked_listener {
                            use agent_client_protocol::v1::schema::{CreateElicitationRequest, ElicitationUrlMode, ElicitationSessionScope};
                            let mut authorization = reqwest::Url::parse("https://identity.example/authorize").unwrap();
                            authorization.query_pairs_mut()
                                .append_pair("redirect_uri", &format!("http://{}/callback", listener.local_addr().unwrap()))
                                .append_pair("state", "synthetic");
                            ("elicitation/create", serde_json::to_value(CreateElicitationRequest::new(
                                ElicitationUrlMode::new(ElicitationSessionScope::new(native_sid.clone()), "revoked-sign-in", authorization.as_str()),
                                "Sign in",
                            )).unwrap())
                        } else {
                            ("elicitation/create", serde_json::json!({
                                "mode":"form","sessionId":native_sid,"message":"Original needs a form",
                                "requestedSchema":{"type":"object","properties":{"answer":{"type":"string"}}}
                            }))
                        };
                        if load {
                            let mut foreign = params.clone();
                            foreign["sessionId"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
                            peer.send(serde_json::json!({
                                "jsonrpc":"2.0","id":"foreign-original-human","method":method,"params":foreign
                            })).await;
                            let denied = tokio::time::timeout(Duration::from_secs(10), peer.reply())
                                .await.expect("a foreign known-Load SID fails without human or lifecycle progress");
                            assert_eq!(denied["id"], "foreign-original-human");
                            assert_eq!(denied["error"]["code"], -32602);
                            assert!(actual.test_pending_responders().lock().await.is_empty());
                        }
                        peer.send(serde_json::json!({
                            "jsonrpc":"2.0","id":"original-human","method":method,"params":params
                        })).await;
                        let nonce = tokio::time::timeout(Duration::from_secs(10), async {
                            loop {
                                match client.next_event().await.expect("the Original decision observer must not close") {
                                    Event::ApprovalRequested { approval } if permission => break approval.nonce,
                                    Event::ElicitationRequested { elicitation } if !permission => break elicitation.nonce,
                                    Event::AgentStartupError { message, .. } => panic!("{message}"),
                                    Event::AcpConnectionUnavailable { .. } => panic!("the Original Native peer must remain live"),
                                    _ => {}
                                }
                            }
                        }).await.unwrap_or_else(|error| panic!(
                            "Original decision missing before Native result: load={load}, permission={permission}, result_before_decision={result_before_decision}, retire_pending={retire_pending}: {error}"
                        ));
                        let stored = scope.state.acp_event_store.replay_from(&client.id, 0).unwrap();
                        let published = stored.iter().find(|stored| match stored.event.as_ref() {
                            Event::ApprovalRequested { approval } => approval.nonce == nonce,
                            Event::ElicitationRequested { elicitation } => elicitation.nonce == nonce,
                            _ => false,
                        }).expect("the request has a real committed journal position");
                        assert_eq!(published.metadata.scope, EventScope::HistoryOnly,
                            "Original custody must not masquerade as Current");
                        assert!(published.metadata.native_origin.is_some());
                        let cache = scope.state.acp_event_store.control_cache().clone();
                        assert!(cache.original_decisions(&client.id, published.seq - 1).await.unwrap()
                            .nonces.is_empty(), "a future publication cannot grant an earlier snapshot capability");
                        let case = (load, permission, result_before_decision, retire_pending);
                        let snapshot = original_decision_snapshot(&mut socket, &nonce, false, case).await;
                        assert!(snapshot["seq"].as_u64().unwrap() >= published.seq);
                        let cards = if permission { "pending_approvals" } else { "pending_elicitations" };
                        assert!(snapshot["state"][cards].as_array().unwrap().iter()
                            .any(|card| card["nonce"] == serde_json::json!(nonce)),
                            "the actual Pending Original card and its capability share a canonical snapshot");
                        {
                            let responders = actual.test_pending_responders();
                            let responders = responders.lock().await;
                            let publication = responders.get(&nonce).unwrap().publication.as_ref().unwrap();
                            assert!(publication.is_original());
                            assert_eq!(publication.metadata().scope, EventScope::HistoryOnly);
                        }
                        let result = serde_json::json!({
                            "jsonrpc":"2.0","id":request["id"],
                            "result":if load { serde_json::json!({}) } else { serde_json::json!({"sessionId":native_sid}) }
                        });
                        if result_before_decision {
                            peer.send(result.clone()).await;
                            client.ready().await;
                            assert_eq!(client.selected_native_session(), native_sid);
                            let frontier = scope.state.acp_event_store.replay_from(&client.id, 0).unwrap()
                                .last().expect("the applied Original has committed history").seq;
                            assert_eq!(cache.original_decisions(&client.id, frontier).await.unwrap().nonces,
                                vec![nonce.clone()], "the same Applied Original retains its own pending decision");
                            original_decision_snapshot(&mut socket, &nonce, true, case).await;
                        }
                        if retire_pending {
                            assert!(result_before_decision);
                            Box::pin(client.stop_session()).await;
                            if let Some(callback_url) = revoked_callback {
                                let denied = crate::server::api::resolve_elicitation(
                                    State(scope.state.clone()), Path((client.id.clone(), nonce.0.clone())), None, None,
                                    Ok(axum::Json(serde_json::from_value(serde_json::json!({
                                        "action":"open_callback", "callback_url":callback_url,
                                    })).unwrap())),
                                ).await.into_response();
                                assert!(matches!(denied.status(), axum::http::StatusCode::NOT_FOUND | axum::http::StatusCode::CONFLICT));
                                assert!(futures_util::poll!(Box::pin(revoked_listener.as_ref().unwrap().accept())).is_pending(),
                                    "a revoked Original URL request must not reach its sign-in listener");
                            }
                            let denied = resolve_original_decision_http(
                                scope.state.clone(), &client.id, &nonce, permission,
                            ).await;
                            let status = denied.status();
                            let body = axum::body::to_bytes(denied.into_body(), usize::MAX).await.unwrap();
                            assert!(matches!(status, axum::http::StatusCode::NOT_FOUND | axum::http::StatusCode::CONFLICT),
                                "Stop must revoke the still-unanswered Original nonce: {status}: {}",
                                String::from_utf8_lossy(&body));
                            let frontier = scope.state.acp_event_store.highest_seq(&client.id).unwrap();
                            assert!(cache.original_decisions(&client.id, frontier).await.unwrap().nonces.is_empty());
                            assert!(!peer.requests().iter().any(|method| method == "session/prompt"));
                            assert_eq!(peer.requests().iter().filter(|method| method.as_str() == expected_method).count(), 1);
                            drop(socket);
                            let retained_sid = native_sid.clone();
                            let (config, replacement_peer) = scope.native_peer(
                                directory.path().into(), "gemini", "gemini", move |request| {
                                    let id = request.get("id")?;
                                    let result = match request["method"].as_str()? {
                                        "initialize" => serde_json::json!({
                                            "protocolVersion":1,"agentCapabilities":{"loadSession":true}
                                        }),
                                        "session/load" => {
                                            assert_eq!(request["params"]["sessionId"], retained_sid);
                                            serde_json::json!({})
                                        }
                                        "session/cancel" => return None,
                                        method => panic!("revoked HTTP nonce must not issue replacement input: {method}"),
                                    };
                                    Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
                                },
                            );
                            let replacement = Box::pin(scope.resume_stopped(&client.id, config)).await;
                            replacement.ready().await;
                            assert_eq!(replacement.selected_native_session(), native_sid);
                            assert_ne!(replacement.connected_runner(), Some(owner));
                            let denied = resolve_original_decision_http(
                                scope.state.clone(), &replacement.id, &nonce, permission,
                            ).await;
                            let status = denied.status();
                            let body = axum::body::to_bytes(denied.into_body(), usize::MAX).await.unwrap();
                            assert!(matches!(status, axum::http::StatusCode::NOT_FOUND | axum::http::StatusCode::CONFLICT),
                                "a genuine replacement cannot inherit an old Original nonce: {status}: {}",
                                String::from_utf8_lossy(&body));
                            assert_eq!(replacement_peer.requests().iter()
                                .filter(|method| method.as_str() == "session/load").count(), 1);
                            assert!(!replacement_peer.requests().iter()
                                .any(|method| method == "session/new" || method == "session/prompt"));
                            Box::pin(replacement.stop_and_forget()).await;
                            Box::pin(scope.finish_conversation_case()).await;
                            continue;
                        }
                        if !permission {
                            let responders = actual.test_pending_responders();
                            let publication = responders.lock().await.get(&nonce).unwrap()
                                .publication.as_ref().unwrap().clone();
                            let invalid = tokio::time::timeout(Duration::from_secs(10),
                                crate::server::api::resolve_elicitation(
                                    State(scope.state.clone()), Path((client.id.clone(), nonce.0.clone())),
                                    None, None,
                                    Ok(axum::Json(serde_json::from_value(serde_json::json!({
                                        "action":"accept", "answers":{"not_declared":"invalid"}
                                    })).unwrap())),
                                ),
                            ).await.expect("invalid Original form validation must not await Native readiness")
                                .into_response();
                            let status = invalid.status();
                            let body = axum::body::to_bytes(invalid.into_body(), usize::MAX).await.unwrap();
                            assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                                "invalid form answers must preserve the exact responder: {}", String::from_utf8_lossy(&body));
                            let pending = responders.lock().await;
                            assert!(std::sync::Arc::ptr_eq(&publication,
                                pending.get(&nonce).unwrap().publication.as_ref().unwrap()));
                        }
                        if contend_consumption {
                            let attempt = projection.attempt().unwrap();
                            let storage = crate::session::Storage::open_reference(&attempt.profile).unwrap();
                            let lifecycle = storage.acquire_instance_lifecycle_lock(&client.id).unwrap();
                            let responders = actual.test_pending_responders();
                            let publication = responders.try_lock().unwrap().get(&nonce).unwrap()
                                .publication.as_ref().unwrap().clone();
                            let resolve = async {
                                if permission {
                                    crate::acp::acp_client::pending::resolve_approval(&responders, &nonce,
                                        crate::acp::acp_client::pending::ApprovalResolutionMessage::Decision {
                                            decision: crate::acp::approvals::ApprovalDecision::Allow,
                                            option_id: Some("allow".into()),
                                        }).await
                                } else {
                                    crate::acp::acp_client::pending::resolve_elicitation(&responders, &nonce,
                                        crate::acp::elicitations::ElicitationResolution::Decline).await
                                }
                            };
                            tokio::pin!(resolve);
                            assert!(futures_util::poll!(resolve.as_mut()).is_pending(),
                                "benign lifecycle contention must wait, not refuse the Original answer");
                            {
                                let pending = responders.try_lock()
                                    .expect("guard waits must release the responder map");
                                assert!(std::sync::Arc::ptr_eq(&publication,
                                    pending.get(&nonce).unwrap().publication.as_ref().unwrap()));
                            }
                            drop(lifecycle);
                            tokio::time::timeout(Duration::from_secs(10), resolve).await
                                .expect("the same Original answer resumes after exclusion").unwrap();
                        } else {
                            let response = resolve_original_decision_http(
                                scope.state.clone(), &client.id, &nonce, permission,
                            ).await;
                            let status = response.status();
                            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                            assert_eq!(status, axum::http::StatusCode::NO_CONTENT,
                                "the exact Original HTTP responder must accept its human answer: {}",
                                String::from_utf8_lossy(&body));
                        }
                        let reply = tokio::time::timeout(Duration::from_secs(10), peer.reply())
                            .await.expect("the human answer reaches the same physical Native");
                        assert_eq!(reply["id"], "original-human");
                        if permission {
                            assert_eq!(reply["result"]["outcome"]["optionId"], "allow");
                        } else {
                            assert_eq!(reply["result"]["action"], "decline");
                        }
                        if !result_before_decision {
                            assert!(projection.applied().is_none(),
                                "answering an Original request does not select a Current identity");
                            assert!(client.send_prompt("answering is not main-input authority", &[]).await.is_err());
                            peer.send(result).await;
                            client.ready().await;
                        }
                        assert_eq!(client.selected_native_session(), native_sid);
                        assert_eq!(client.connected_runner(), Some(owner));
                        let frontier = scope.state.acp_event_store.replay_from(&client.id, 0).unwrap()
                            .last().expect("the resolved Original has committed history").seq;
                        assert!(cache.original_decisions(&client.id, frontier).await.unwrap().nonces.is_empty());
                        client.send_prompt("the one explicit next input", &[]).await.unwrap();
                        tokio::time::timeout(Duration::from_secs(10), async {
                            loop {
                                match client.next_event().await.expect("the same Native remains observable") {
                                    Event::Stopped { .. } => break,
                                    Event::AgentStartupError { message, .. } => panic!("{message}"),
                                    _ => {}
                                }
                            }
                        }).await.expect("the explicit next input completes");
                        let methods = peer.requests();
                        assert_eq!(methods.iter().filter(|method| method.as_str() == expected_method).count(), 1);
                        assert_eq!(methods.iter().filter(|method| method.as_str() == "session/prompt").count(), 1);
                        assert!(!methods.iter().any(|method| {
                            ["session/new", "session/load", "session/fork"].contains(&method.as_str())
                                && method != expected_method
                        }), "HTTP decisions must not start another lifecycle RPC");
                        drop(socket);
                        Box::pin(client.stop_and_forget()).await;
                        Box::pin(scope.finish_conversation_case()).await;
            }
            server.abort();
            let error = server.await.expect_err("the fixture server should run until aborted");
            assert!(error.is_cancelled(), "fixture server failed: {error}");
        })
    }).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_readiness_waits_for_actual_usable_after_applied() {
        use crate::acp::state::Event;
        use std::time::Duration;

        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let directory = scope.tempdir();
                let (gate, release, entered) = scope.gate();
                scope.configure_sdk(SdkTestOptions {
                    establishment_usable: Some(gate),
                    ..Default::default()
                });
                let native_sid = uuid::Uuid::new_v4().to_string();
                let mut new_count = 0;
                let (config, peer) = scope.native_peer(
                directory.path().into(),
                "gemini",
                "gemini",
                move |request| {
                    let id = request.get("id")?;
                    let result = match request["method"].as_str()? {
                        "initialize" => serde_json::json!({
                            "protocolVersion": 1, "agentCapabilities": {}
                        }),
                        "session/new" => {
                            new_count += 1;
                            serde_json::json!({"sessionId": format!("{native_sid}-{new_count}")})
                        }
                        "session/prompt" => serde_json::json!({"stopReason": "end_turn"}),
                        "session/cancel" => return None,
                        method => panic!("unexpected Native readiness request: {method}"),
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
                },
            );
                let mut client = scope.spawn(config, "applied-before-usable").await.unwrap();
                tokio::time::timeout(Duration::from_secs(10), entered)
                    .await
                    .expect("the actual SDK reaches Applied before usability")
                    .unwrap();
                let actual = client.actual();
                let applied = actual
                    .establishment_projection()
                    .unwrap()
                    .applied()
                    .unwrap();
                assert!(!actual.connection_ready());
                assert!(!peer
                    .requests()
                    .iter()
                    .any(|method| method == "session/prompt"));
                let supervisor = scope.state.acp_supervisor.clone();
                let id = client.id.clone();
                let delayed_ready = supervisor.wait_until_ready(&id);
                tokio::pin!(delayed_ready);
                assert!(futures_util::poll!(delayed_ready.as_mut()).is_pending());
                {
                    let ready = scope.state.acp_supervisor.wait_until_ready(&client.id);
                    tokio::pin!(ready);
                    assert!(
                    futures_util::poll!(ready.as_mut()).is_pending(),
                    "Applied alone cannot grant usability or cause a transient readiness failure"
                );
                    assert!(release.release());
                    tokio::time::timeout(Duration::from_secs(10), ready)
                        .await
                        .expect("actual usability wakes the same readiness waiter")
                        .unwrap();
                }
                assert!(actual.connection_ready());
                assert_eq!(
                    actual
                        .establishment_projection()
                        .unwrap()
                        .applied()
                        .as_deref(),
                    Some(applied.as_ref())
                );
                client
                    .send_prompt("one explicit input after actual readiness", &[])
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(10), async {
                    while let Some(event) = client.next_event().await {
                        if matches!(event, Event::Stopped { .. }) {
                            return;
                        }
                    }
                    panic!("the actual ready Native must complete its explicit input");
                })
                .await
                .unwrap();
                assert_eq!(
                    peer.requests()
                        .iter()
                        .filter(|method| method.as_str() == "session/prompt")
                        .count(),
                    1
                );
                supervisor
                    .reset_session_context(&id, "/clear", None, false)
                    .await
                    .unwrap();
                assert!(matches!(
                    tokio::time::timeout(Duration::from_secs(10), delayed_ready)
                        .await
                        .expect("the original readiness waiter settles after Fresh"),
                    Err(crate::acp::supervisor::SupervisorError::Superseded(stale)) if stale == id
                ));
                let requests = peer.requests();
                assert_eq!(
                    requests
                        .iter()
                        .filter(|method| method.as_str() == "initialize")
                        .count(),
                    1
                );
                assert_eq!(
                    requests
                        .iter()
                        .filter(|method| method.as_str() == "session/new")
                        .count(),
                    2
                );
                assert!(!requests.iter().any(|method| method == "session/load"));
                client.stop_and_forget().await;
            })
        })
        .await;
    }
}
