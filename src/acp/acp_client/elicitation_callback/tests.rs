use super::*;
use crate::acp::acp_client::pending::{ElicitationResolutionMessage, PendingResponder};
use crate::acp::elicitations::{Elicitation, ElicitationOutcome};
use crate::acp::state::AcpSessionId;
use std::cell::Cell;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

fn authorization(redirect: &str) -> String {
    let mut url = Url::parse("https://identity.example/authorize").unwrap();
    url.query_pairs_mut()
        .append_pair("redirect_uri", redirect)
        .append_pair("state", "expected");
    url.into()
}

fn callback(redirect: &str) -> String {
    let mut url = Url::parse(redirect).unwrap();
    url.query_pairs_mut()
        .append_pair("state", "expected")
        .append_pair("code", "secret");
    url.into()
}

async fn parked(
    redirect: &str,
) -> (
    AcpClient,
    Nonce,
    oneshot::Receiver<ElicitationResolutionMessage>,
) {
    let (client, _) = AcpClient::fake(AcpSessionId("callback-test".into()), None);
    let nonce = Nonce::new();
    let (tx, rx) = oneshot::channel();
    client.pending_responders.lock().await.insert(
        nonce.clone(),
        PendingResponder {
            resolver: PendingResolver::Elicitation {
                elicitation: Box::new(Elicitation {
                    nonce: nonce.clone(),
                    message: "Sign in".into(),
                    title: None,
                    description: None,
                    tool_call_id: None,
                    requested_at: crate::time::Timestamp::now(),
                    resolved: None,
                    kind: ElicitationKind::Url {
                        url: authorization(redirect),
                        elicitation_id: "login".into(),
                    },
                }),
                resolver: tx,
                callback_in_flight: Default::default(),
            },
            publication: None,
        },
    );
    (client, nonce, rx)
}

#[test]
fn callback_requires_exact_redirect_state_and_unambiguous_queries() {
    let target = "http://localhost:43210/callback?fixed=yes";
    let auth = authorization(target);
    let good = callback(target);
    assert_eq!(
        validate_callback(&auth, &good, &[]).unwrap().1.ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    );
    for bad in [
        good.replace("localhost", "127.0.0.1"),
        good.replace("43210", "43211"),
        good.replace("/callback", "/other"),
        good.replace("http:", "https:"),
        good.replace("expected", "wrong"),
        good.replace("fixed=yes", "fixed=no"),
        good.replace("localhost", "example.com"),
        good.replace("localhost", "user@localhost"),
        good.replace("localhost", "@localhost"),
        format!("{good}#fragment"),
        format!("{good}&state=expected"),
        format!("{good}&code=second"),
        good.replace("code=secret", "error=access_denied"),
        good.replace("code=secret", "code="),
    ] {
        assert_eq!(
            validate_callback(&auth, &bad, &[]).unwrap_err(),
            ElicitationCallbackError::Invalid
        );
    }
    for (suffix, valid) in [
        ("&resource=one&resource=two", true),
        ("&resource=one&resource=two&state=expected", false),
        ("&resource=one&resource=two&redirect_uri=x", false),
        ("&state=expected", false),
        ("&redirect_uri=x", false),
    ] {
        assert_eq!(
            validate_callback(&format!("{auth}{suffix}"), &good, &[]).is_ok(),
            valid,
            "{suffix}"
        );
    }
    for bad in [
        authorization("https://localhost:43210/callback"),
        authorization("http://example.com/callback"),
        authorization("http://localhost:43210/callback?a=1&a=2"),
        auth.replace("state=expected", "state="),
    ] {
        assert_eq!(
            validate_callback(&bad, &good, &[]).unwrap_err(),
            ElicitationCallbackError::Unsupported
        );
    }
    assert_eq!(
        validate_callback(&auth, &good, &[43210]).unwrap_err(),
        ElicitationCallbackError::DaemonPort
    );
    for target in ["http://127.12.0.1:43210/cb", "http://[::1]:43210/cb"] {
        assert!(validate_callback(&authorization(target), &callback(target), &[]).is_ok());
    }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).await.unwrap();
        bytes.push(byte[0]);
        assert!(bytes.len() < 8192);
    }
    String::from_utf8(bytes).unwrap()
}

#[tokio::test]
async fn callback_delivery_bypasses_proxy_refuses_redirects_and_retries_pending_errors() {
    let phase = Cell::new("binding synthetic callback and proxy listeners");
    let _diag = crate::test_diag::on_panic("callback delivery and retry", || {
        format!("phase: {}", phase.get())
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect = format!(
        "http://localhost:{}/callback?fixed=yes",
        listener.local_addr().unwrap().port()
    );
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let _env = crate::session::test_support::EnvGuard::set(&[
        ("HTTP_PROXY", proxy_url.as_str()),
        ("http_proxy", proxy_url.as_str()),
        ("ALL_PROXY", proxy_url.as_str()),
        ("all_proxy", proxy_url.as_str()),
        ("NO_PROXY", ""),
        ("no_proxy", ""),
    ]);
    let (client, nonce, mut answer) = parked(&redirect).await;
    let redirect_status = format!("302 Found\r\nLocation: {proxy_url}/must-not-follow");
    let server = tokio::spawn(async move {
        for status in ["500 Failed", redirect_status.as_str()] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            assert!(request
                .starts_with("GET /callback?fixed=yes&state=expected&code=secret HTTP/1.1\r\n"));
            stream
                .write_all(
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
        }
    });
    phase.set("awaiting failed HTTP response");
    assert!(matches!(
        client
            .forward_elicitation_callback(nonce.clone(), &callback(&redirect), &[])
            .await,
        Err(AcpError::ElicitationCallback(
            ElicitationCallbackError::Failed
        ))
    ));
    assert!(matches!(
        answer.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    phase.set("retrying against redirecting listener");
    client
        .forward_elicitation_callback(nonce.clone(), &callback(&redirect), &[])
        .await
        .unwrap();
    assert_eq!(answer.await.unwrap().outcome, ElicitationOutcome::Accepted);
    server.await.unwrap();
    phase.set("checking proxy and consumed nonce");
    assert!(futures_util::poll!(Box::pin(proxy.accept())).is_pending());
    assert!(matches!(
        client
            .forward_elicitation_callback(nonce, &callback(&redirect), &[])
            .await,
        Err(AcpError::UnknownNonce)
    ));
}

#[tokio::test]
async fn callback_localhost_reaches_an_ipv6_only_listener_once() {
    let phase = Cell::new("binding the IPv6 listener");
    let _diag = crate::test_diag::on_panic("IPv6-only localhost delivery", || {
        format!("phase: {}", phase.get())
    });
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let redirect = format!("http://localhost:{port}/callback");
    let (client, nonce, answer) = parked(&redirect).await;
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        assert!(request.starts_with("GET /callback?state=expected&code=secret HTTP/1.1\r\n"));
        assert!(request
            .to_ascii_lowercase()
            .contains(&format!("\r\nhost: localhost:{port}\r\n")));
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    };
    let callback_url = callback(&redirect);
    let delivery = client.forward_elicitation_callback(nonce, &callback_url, &[]);
    phase.set("awaiting callback delivery and listener response");
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(delivery, server)
    })
    .await
    .unwrap();
    result.unwrap();
    phase.set("checking acceptance and no repeat delivery");
    assert_eq!(answer.await.unwrap().outcome, ElicitationOutcome::Accepted);
    assert!(futures_util::poll!(Box::pin(listener.accept())).is_pending());
}

#[tokio::test]
async fn callback_timeout_keeps_pending_and_blocks_competing_resolutions() {
    let phase = Cell::new("binding the stall listener");
    let _diag = crate::test_diag::on_panic("callback timeout and competing resolutions", || {
        format!("phase: {}", phase.get())
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect = format!(
        "http://127.0.0.1:{}/callback",
        listener.local_addr().unwrap().port()
    );
    let (client, nonce, mut answer) = parked(&redirect).await;
    let (seen_tx, mut seen_rx) = mpsc::channel(1);
    let (release, stalled) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await;
        seen_tx.send(()).await.unwrap();
        stalled
            .await
            .expect("release the stalled callback listener");
        drop(stream);
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    });
    let callback_url = callback(&redirect);
    let mut send = Box::pin(forward_callback_with_timeout(
        &client.pending_responders,
        nonce.clone(),
        &callback_url,
        &[],
        Duration::from_secs(1),
        None,
        None,
    ));
    phase.set("waiting for listener to see the first request");
    tokio::select! {
        result = &mut send => panic!("completed before listener: {result:?}"),
        result = seen_rx.recv() => assert_eq!(result, Some(())),
    }
    phase.set("checking competing resolutions during stalled HTTP");
    assert!(matches!(
        client
            .resolve_elicitation(nonce.clone(), ElicitationResolution::Open)
            .await,
        Err(AcpError::ElicitationCallback(
            ElicitationCallbackError::Busy
        ))
    ));
    assert!(matches!(
        client
            .forward_elicitation_callback(nonce.clone(), &callback(&redirect), &[])
            .await,
        Err(AcpError::ElicitationCallback(
            ElicitationCallbackError::Busy
        ))
    ));
    phase.set("waiting for the original delivery to time out");
    let Err(AcpError::ElicitationCallback(error @ ElicitationCallbackError::Failed)) = send.await
    else {
        panic!("expected unconfirmed delivery after the listener received the request");
    };
    assert_eq!(
        error.to_string(),
        "Delivery of the sign-in address was not confirmed. Check whether sign-in completed before sending the address again."
    );
    assert!(matches!(
        answer.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    phase.set("retrying after timeout");
    release.send(()).unwrap();
    client
        .forward_elicitation_callback(nonce, &callback(&redirect), &[])
        .await
        .unwrap();
    answer.await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn callback_removed_after_admission_never_connects() {
    let phase = Cell::new("binding the listener");
    let _diag = crate::test_diag::on_panic("callback removal after admission", || {
        format!("phase: {}", phase.get())
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect = format!("http://{}/callback", listener.local_addr().unwrap());
    let (client, nonce, answer) = parked(&redirect).await;
    let (entered_tx, entered) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let callback_url = callback(&redirect);
    let delivery = forward_callback_with_timeout(
        &client.pending_responders,
        nonce.clone(),
        &callback_url,
        &[],
        CALLBACK_TIMEOUT,
        Some((entered_tx, released)),
        None,
    );
    tokio::pin!(delivery);
    phase.set("waiting for pre-transmission gate");
    tokio::select! {
        result = &mut delivery => panic!("delivery bypassed its pre-transmission gate: {result:?}"),
        result = entered => result.unwrap(),
    }
    phase.set("removing the responder before transmission");
    let removed = client
        .pending_responders
        .lock()
        .await
        .remove(&nonce)
        .unwrap();
    drop(removed);
    phase.set("checking cancelled delivery and listener");
    release.send(()).unwrap();
    assert!(matches!(delivery.await, Err(AcpError::UnknownNonce)));
    assert!(
        answer.await.is_err(),
        "removal cannot manufacture an Open decision"
    );
    assert!(
        futures_util::poll!(Box::pin(listener.accept())).is_pending(),
        "removal before transmission must prevent even a TCP connection"
    );
}

#[tokio::test]
async fn callback_stale_nonce_and_daemon_port_never_forward() {
    let phase = Cell::new("binding the listener");
    let _diag =
        crate::test_diag::on_panic("callback rejects stale nonces and daemon ports", || {
            format!("phase: {}", phase.get())
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let (client, nonce, mut answer) = parked(&redirect).await;
    phase.set("checking state binding and blocked port");
    assert!(matches!(
        client
            .forward_elicitation_callback(
                nonce.clone(),
                &callback(&redirect).replace("expected", "wrong"),
                &[]
            )
            .await,
        Err(AcpError::ElicitationCallback(
            ElicitationCallbackError::Invalid
        ))
    ));
    assert!(matches!(
        answer.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        client
            .forward_elicitation_callback(nonce.clone(), &callback(&redirect), &[port])
            .await,
        Err(AcpError::ElicitationCallback(
            ElicitationCallbackError::DaemonPort
        ))
    ));
    phase.set("checking dead and unknown nonces without a connection");
    drop(answer);
    assert!(matches!(
        client
            .forward_elicitation_callback(nonce, &callback(&redirect), &[])
            .await,
        Err(AcpError::UnknownNonce)
    ));
    assert!(matches!(
        client
            .forward_elicitation_callback(Nonce::new(), &callback(&redirect), &[])
            .await,
        Err(AcpError::UnknownNonce)
    ));
    assert!(futures_util::poll!(Box::pin(listener.accept())).is_pending());
}
