//! Notifications to the phone app through Expo's push service, which hands them to Apple.
//!
//! Unused until the app asks for them: only its `expo:` address leads here. The notification itself
//! is encrypted for the phone. Expo and Apple see that address, the neutral text, how long to keep
//! the message, the ids that let them recognise messages of the same server or about the same thing,
//! and each message's size and time. They can tell a message that shows nothing apart. Expo also sees the daemon's internet address.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::needs_you::{self, NeedsYou};
use super::push::{deliver_all, device_id, PushState, Subscription};
use super::push_send::{b64url, encrypt_aes128gcm, SendOutcome};

/// The phone app's name.
pub(super) const APP_NAME: &str = "aoe";

/// Fixed, so a stored address can never choose where a message goes. Tests reach only the
/// pretend service they start.
#[cfg(not(test))]
const SERVICE: &str = "https://exp.host/--/api/v2/push";
#[cfg(test)]
const SERVICE: &str = "http://127.0.0.1:1";

/// Largest content whose encrypted form still fits the 4,096 bytes Apple allows a message,
/// next to the neutral text and what Expo adds.
const MAX_CONTENT_BYTES: usize = 2_500;

/// Expo asks senders to wait a few seconds before they try again.
#[cfg(not(test))]
const RETRY_AFTER: Duration = Duration::from_secs(3);
#[cfg(test)]
const RETRY_AFTER: Duration = Duration::ZERO;

/// Apple's answer to a message is ready by then.
const RECEIPT_AFTER: Duration = Duration::from_secs(15 * 60);

/// Expo drops the answers after a day.
const RECEIPT_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// Most receipts Expo gives in one request.
const MAX_TICKETS: usize = 1_000;

/// The tag of a message that shows nothing and only brings the number for the app's icon. One
/// tag, so that the newest replaces the ones a phone has not fetched yet.
const NUMBER_TAG: &str = "aoe-needs-you";

/// How long the number has to differ before such a message goes out. What changes together goes
/// together, and a notification that brings the number makes it unnecessary.
const NUMBER_WAITS: Duration = Duration::from_secs(60);

/// Apple may drop them when a phone gets more than two or three an hour.
const NUMBERS_APART: Duration = Duration::from_secs(20 * 60);

const NUMBER_TTL_SECS: u32 = 24 * 60 * 60;

pub struct Expo {
    service: String,
    /// Where the number comes from. Unset until the Daemon runs.
    state: OnceLock<Weak<super::AppState>>,
    /// In memory only, like `started`: a restart counts as a silent message, so that restarts
    /// can't add up to too many.
    numbers: Mutex<HashMap<String, SentNumber>>,
    started: Instant,
    /// In memory only: after a restart the next message brings a new one.
    tickets: Mutex<Vec<Ticket>>,
    /// Cancelled when aoe stops.
    pub shutdown: CancellationToken,
}

/// Expo took a message for a phone; Apple's answer can be fetched under `id`.
struct Ticket {
    id: String,
    endpoint: String,
    generation: u64,
    /// The time of the number that the message brought.
    number: Option<i64>,
    sent: Instant,
    /// When to ask for the answer next.
    ask: Instant,
}

/// What a phone knows about the number.
#[derive(Default)]
struct SentNumber {
    /// The last one it got, and the subscription's generation then: with new keys the app may
    /// have been installed again.
    last: Option<(u64, NeedsYou)>,
    /// Since when the number is another one.
    differs: Option<Instant>,
    silent: Option<Instant>,
}

impl Default for Expo {
    fn default() -> Self {
        Self {
            service: SERVICE.to_string(),
            state: Default::default(),
            numbers: Default::default(),
            started: Instant::now(),
            tickets: Default::default(),
            shutdown: Default::default(),
        }
    }
}

impl Expo {
    fn keep_ticket(&self, reply: &Value, subscription: &Subscription, number: Option<i64>) {
        let Some(id) = reply["data"]["id"].as_str() else {
            return;
        };
        let sent = Instant::now();
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        if tickets.len() < MAX_TICKETS {
            tickets.push(Ticket {
                id: id.to_string(),
                endpoint: subscription.endpoint.clone(),
                generation: subscription.generation,
                number,
                sent,
                ask: sent + RECEIPT_AFTER,
            });
        }
    }

    fn sent_number(&self, phone: &Subscription, number: NeedsYou) {
        let mut numbers = self.numbers.lock().unwrap_or_else(|e| e.into_inner());
        let sent = numbers.entry(phone.endpoint.clone()).or_default();
        let newer = |(generation, last): (u64, NeedsYou)| {
            (generation, last.at) > (phone.generation, number.at)
        };
        if !sent.last.is_some_and(newer) {
            sent.last = Some((phone.generation, number));
            sent.differs = None;
        }
    }

    /// The phone did not get this message, so what it brought goes out again, unless something newer has.
    fn number_was_lost(&self, ticket: &Ticket) {
        let mut numbers = self.numbers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sent) = numbers.get_mut(&ticket.endpoint) {
            sent.last.take_if(|(generation, last)| {
                *generation == ticket.generation && Some(last.at) == ticket.number
            });
        }
    }

    /// Whether `phone` should get a silent message with `number` now. Yes counts as sent.
    fn number_is_due(&self, phone: &Subscription, number: NeedsYou, now: Instant) -> bool {
        let mut numbers = self.numbers.lock().unwrap_or_else(|e| e.into_inner());
        let sent = numbers.entry(phone.endpoint.clone()).or_default();
        // By its time: since the same count was sent, the open page may have told the app another.
        let known = |(generation, last): (u64, NeedsYou)| {
            generation == phone.generation && last.at == number.at
        };
        if sent.last.is_some_and(known) {
            sent.differs = None;
            return false;
        }
        let differs = *sent.differs.get_or_insert(now);
        let before = sent.silent.unwrap_or(self.started);
        if now.duration_since(differs) < NUMBER_WAITS || now.duration_since(before) < NUMBERS_APART
        {
            return false;
        }
        sent.silent = Some(now);
        true
    }

    /// Wait until a message may be tried again. False when aoe stops, which leaves no time for it.
    pub(super) async fn may_retry(&self) -> bool {
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => false,
            _ = tokio::time::sleep(RETRY_AFTER) => true,
        }
    }

    fn take_due(&self, now: Instant) -> Vec<Ticket> {
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        let (due, wait) = tickets
            .drain(..)
            .filter(|t| now.duration_since(t.sent) < RECEIPT_KEPT)
            .partition(|t| now >= t.ask);
        *tickets = wait;
        due
    }

    /// Ask for these again later, as far as there is room.
    fn put_back(&self, mut open: Vec<Ticket>, now: Instant) {
        for ticket in &mut open {
            ticket.ask = now + RECEIPT_AFTER;
        }
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        let room = MAX_TICKETS.saturating_sub(tickets.len());
        tickets.extend(open.into_iter().take(room));
    }
}

/// Fetch Apple's answers to the messages.
pub(super) fn spawn_receipts(state: Arc<super::AppState>) {
    let Some(push) = state.push.clone() else {
        return;
    };
    let work = state.runtime.work.clone();
    work.spawn("server.push_receipts", async move {
        let client = match super::push_send::build_client() {
            Ok(client) => client,
            Err(e) => {
                tracing::error!(target: "push", error = %e, "push: receipts have no reqwest client");
                return;
            }
        };
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = state.shutdown.cancelled() => return,
                _ = tick.tick() => {}
            }
            if let Err(e) = check_receipts(&push, &client, Instant::now()).await {
                tracing::warn!(target: "push", error = %e, "push: no receipts from Expo");
            }
        }
    });
}

/// Whether the app said that it takes silent messages, and so knows the number.
fn takes_number(phone: &Subscription) -> bool {
    phone.silent == Some(true) && token(&phone.endpoint).is_some()
}

/// Tell the phones when the number changed and no notification brought it.
pub(super) fn spawn_numbers(state: &Arc<super::AppState>) {
    let Some(push) = state.push.clone() else {
        return;
    };
    _ = push.expo.state.set(Arc::downgrade(state));
    let work = state.runtime.work.clone();
    let state = state.clone();
    work.spawn("server.push_numbers", async move {
        let client = match super::push_send::build_client() {
            Ok(client) => client,
            Err(e) => {
                tracing::error!(target: "push", error = %e, "push: numbers have no reqwest client");
                return;
            }
        };
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = state.shutdown.cancelled() => return,
                _ = tick.tick() => {}
            }
            send_numbers(&state, &push, &client, Instant::now()).await;
        }
    });
}

async fn send_numbers(
    state: &Arc<super::AppState>,
    push: &PushState,
    client: &reqwest::Client,
    now: Instant,
) {
    let mut phones = push.store.snapshot().await;
    phones.retain(takes_number);
    if phones.is_empty() {
        return;
    }
    let Some(number) = needs_you::current(state).await else {
        return;
    };
    phones.retain(|phone| push.expo.number_is_due(phone, number, now));
    let payload = json!({"tag": NUMBER_TAG, "badge": number.count, "badgeAt": number.at});
    let messages = phones.into_iter().map(|p| (p, payload.clone())).collect();
    let logins = &state.login_manager;
    deliver_all(push, logins, client, messages, NUMBER_TTL_SECS, false).await;
}

async fn fetch_receipts(expo: &Expo, client: &reqwest::Client, due: &[Ticket]) -> Result<Value> {
    let ids: Vec<&str> = due.iter().map(|t| t.id.as_str()).collect();
    let response = client
        .post(format!("{}/getReceipts", expo.service))
        .json(&json!({ "ids": ids }))
        .send()
        .await?;
    Ok(response.error_for_status()?.json().await?)
}

/// Note what Apple refused, and remove the phones whose app is gone. One that signed up again since
/// then stays.
async fn check_receipts(push: &PushState, client: &reqwest::Client, now: Instant) -> Result<()> {
    let due = push.expo.take_due(now);
    if due.is_empty() {
        return Ok(());
    }
    let reply = match fetch_receipts(&push.expo, client, &due).await {
        Ok(reply) => reply,
        Err(e) => {
            push.expo.put_back(due, now);
            return Err(e);
        }
    };
    // Expo leaves out an answer it does not have yet.
    let (answered, mut open): (Vec<_>, Vec<_>) = due
        .into_iter()
        .partition(|t| reply["data"][&t.id].is_object());
    for ticket in answered {
        let receipt = &reply["data"][&ticket.id];
        if receipt["status"] != "error" {
            continue;
        }
        let code = error_code(receipt);
        tracing::warn!(target: "push", code, "push: Apple did not take the message");
        let store = &push.store;
        let outcome = refusal(code);
        if outcome == SendOutcome::Failed {
            push.expo.number_was_lost(&ticket);
        }
        if outcome == SendOutcome::Rejected {
            let row = store.get(&ticket.endpoint).await;
            if let Some(row) = row.filter(|row| row.generation == ticket.generation) {
                store.record_delivery(&row, outcome).await;
            }
        }
        if outcome != SendOutcome::Gone {
            continue;
        }
        let saved = store
            .retire(&ticket.endpoint, ticket.generation, outcome)
            .await;
        if let Err(e) = saved {
            tracing::warn!(target: "push", error = %e, "push: phone's removal not saved");
            open.push(ticket);
        }
    }
    push.expo.put_back(open, now);
    Ok(())
}

/// The phone's Expo token in an `expo:ExponentPushToken[...]` address. Whoever has the token can
/// notify that phone, so it is never logged.
pub fn token(endpoint: &str) -> Option<&str> {
    let token = endpoint.strip_prefix("expo:")?;
    let id = token
        .strip_prefix("ExponentPushToken[")?
        .strip_suffix(']')?;
    let valid = (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    valid.then_some(token)
}

/// What the phone decrypts: the payload, which loses the number and then its buttons when it is
/// too big with them. `None` when it is too big either way.
fn content(payload: &mut Value) -> Result<Option<Vec<u8>>> {
    for extra in [&[][..], &["badge", "badgeAt"], &["actions"]] {
        if let Some(fields) = payload.as_object_mut() {
            fields.retain(|name, _| !extra.contains(&name.as_str()));
        }
        let content = serde_json::to_vec(payload)?;
        if content.len() <= MAX_CONTENT_BYTES {
            return Ok(Some(content));
        }
    }
    Ok(None)
}

/// `token` is the one in the subscription's address.
pub(super) async fn send(
    client: &reqwest::Client,
    expo: &Expo,
    subscription: &Subscription,
    token: &str,
    mut payload: Value,
    ttl_secs: u32,
) -> Result<SendOutcome> {
    // A phone has one token for all its computers, but a key pair for each. The key's name tells
    // the app which one to use, and keeps one computer's notification from replacing another's.
    let key = &subscription.p256dh;
    let tag = payload["tag"].as_str().unwrap_or_default();
    let collapse_id = device_id(&format!("{key}\n{tag}"));
    let silent = tag == NUMBER_TAG;
    if !silent && takes_number(subscription) {
        let state = expo.state.get().and_then(Weak::upgrade);
        if let Some(state) = state {
            if let Some(number) = needs_you::current(&state).await {
                payload["badge"] = json!(number.count);
                payload["badgeAt"] = json!(number.at);
            }
        }
    }
    let Some(content) = content(&mut payload)? else {
        tracing::warn!(target: "push", "push: content too big for the phone app");
        return Ok(SendOutcome::TooLarge);
    };
    let mut message = json!({
        "to": token,
        "ttl": ttl_secs,
        "collapseId": collapse_id,
        "data": {
            "key": device_id(key),
            "message": b64url(&encrypt_aes128gcm(subscription, &content)?),
        },
    });
    if silent {
        message["contentAvailable"] = json!(true);
        message["priority"] = json!("normal");
    } else {
        message["title"] = json!(APP_NAME);
        message["body"] = json!("You have a new notification");
        message["sound"] = json!("default");
        message["mutableContent"] = json!(true);
    }
    let response = client
        .post(format!("{}/send", expo.service))
        .json(&message)
        .send()
        .await?;
    let status = response.status().as_u16();
    let reply = response.json().await.unwrap_or(Value::Null);
    let outcome = classify(status, &reply);
    if outcome == SendOutcome::Delivered {
        let at = payload["badgeAt"].as_i64();
        expo.keep_ticket(&reply, subscription, at);
        if let (Some(count), Some(at)) = (payload["badge"].as_u64(), at) {
            expo.sent_number(subscription, NeedsYou { count, at });
        }
    } else {
        // Expo repeats the phone's token in its messages, so only the code is logged.
        tracing::warn!(target: "push",
            status,
            code = error_code(&reply["data"]),
            outcome = outcome.as_str(),
            "push: Expo did not take the message"
        );
    }
    Ok(outcome)
}

/// Read Expo's answer to one message. Only `DeviceNotRegistered` speaks about the phone; a 404
/// or 410 is about Expo's own address.
fn classify(status: u16, reply: &Value) -> SendOutcome {
    match status {
        200..=299 if reply["data"]["status"] == "ok" => SendOutcome::Delivered,
        // Cut off, or not Expo's. A second copy replaces the first on the phone.
        200..=299 if reply.is_null() => SendOutcome::Failed,
        200..=299 => refusal(error_code(&reply["data"])),
        413 => SendOutcome::TooLarge,
        429 | 500.. => SendOutcome::Failed,
        _ => SendOutcome::Rejected,
    }
}

fn refusal(code: &str) -> SendOutcome {
    match code {
        "DeviceNotRegistered" => SendOutcome::Gone,
        "MessageTooBig" => SendOutcome::TooLarge,
        "MessageRateExceeded" => SendOutcome::Failed,
        _ => SendOutcome::Rejected,
    }
}

/// The error code of a ticket or receipt, as one of the documented names.
fn error_code(ticket: &Value) -> &'static str {
    let code = ticket["details"]["error"].as_str().unwrap_or_default();
    [
        "DeviceNotRegistered",
        "MessageTooBig",
        "MessageRateExceeded",
        "MismatchSenderId",
        "InvalidCredentials",
    ]
    .into_iter()
    .find(|known| *known == code)
    .unwrap_or("other")
}

#[cfg(test)]
mod tests {
    use super::super::login::LoginManager;
    use super::super::push::{base64_url_decode, deliver, deliver_while, login_binding, PushState};
    use super::*;
    use axum::{extract::State, http::StatusCode, http::Uri, Json};
    use tokio::sync::{mpsc, oneshot};

    const PHONE: &str = "expo:ExponentPushToken[example]";

    /// A request to the pretend service: its path, its body, and where the answer goes.
    type Request = (String, Value, oneshot::Sender<(u16, Value)>);

    /// Stands in for Expo; the test answers each request itself.
    struct FakeExpo(mpsc::UnboundedReceiver<Request>);

    impl FakeExpo {
        async fn start(push: &mut PushState) -> Self {
            async fn ask(
                State(requests): State<mpsc::UnboundedSender<Request>>,
                uri: Uri,
                body: axum::body::Bytes,
            ) -> (StatusCode, Json<Value>) {
                let (reply, answer) = oneshot::channel();
                // A browser's message is not JSON.
                let body = serde_json::from_slice(&body).unwrap_or_default();
                requests.send((uri.path().into(), body, reply)).unwrap();
                let (status, body) = answer.await.unwrap();
                (StatusCode::from_u16(status).unwrap(), Json(body))
            }
            let (requests, received) = mpsc::unbounded_channel();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            push.expo.service = format!("http://{}", listener.local_addr().unwrap());
            let app = axum::Router::new().fallback(ask).with_state(requests);
            tokio::spawn(async move { axum::serve(listener, app).await });
            Self(received)
        }

        async fn next(&mut self) -> Request {
            let wait = std::time::Duration::from_secs(10);
            let next = tokio::time::timeout(wait, self.0.recv()).await;
            next.expect("a request to Expo").unwrap()
        }

        /// Answer the next request, and return its path and body.
        async fn answer(&mut self, status: u16, reply: Value) -> (String, Value) {
            let (path, body, answer) = self.next().await;
            answer.send((status, reply)).unwrap();
            (path, body)
        }
    }

    /// A signed-in phone, and the pretend service its notifications go to.
    async fn signed_in_phone() -> (tempfile::TempDir, PushState, LoginManager, String, FakeExpo) {
        use p256::elliptic_curve::sec1::ToSec1Point;
        let dir = tempfile::tempdir().unwrap();
        let mut push = PushState::init(dir.path()).unwrap();
        let expo = FakeExpo::start(&mut push).await;
        let logins = LoginManager::new(Some("pass"));
        let login = logins.create_session(&[1; 32], "203.0.113.7", "UA").await;
        let key = p256::SecretKey::from_slice(&[7; 32]).unwrap().public_key();
        let phone = Subscription {
            endpoint: PHONE.into(),
            p256dh: b64url(key.to_sec1_point(false).as_bytes()),
            auth: b64url(&[9; 16]),
            owner_token_hash: [0; 32],
            user_agent: String::new(),
            created_at: crate::time::Timestamp::now(),
            generation: 0,
            origin: "https://aoe.example.test".into(),
            login: Some(login_binding(&login)),
            registration: "reg-1".into(),
            client: None,
            silent: None,
        };
        push.store.upsert(phone).await.unwrap();
        (dir, push, logins, login, expo)
    }

    /// Open a message with the phone's keys, as the app does.
    fn open(message: &Value) -> Value {
        use aes_gcm::{aead::Aead, Aes128Gcm, KeyInit};
        use p256::elliptic_curve::sec1::ToSec1Point;
        use sha2::Sha256;
        let body = base64_url_decode(message.as_str().unwrap()).unwrap();
        let (salt, sender, sealed) = (&body[..16], &body[21..86], &body[86..]);
        let key = p256::SecretKey::from_slice(&[7; 32]).unwrap();
        let sender_key = p256::PublicKey::from_sec1_bytes(sender).unwrap();
        let shared = p256::ecdh::diffie_hellman(key.to_nonzero_scalar(), sender_key.as_affine());
        let mut info = b"WebPush: info\0".to_vec();
        info.extend_from_slice(key.public_key().to_sec1_point(false).as_bytes());
        info.extend_from_slice(sender);
        let derive = |salt: &[u8], secret: &[u8], info: &[u8], out: &mut [u8]| {
            let kdf = hkdf::Hkdf::<Sha256>::new(Some(salt), secret);
            kdf.expand(info, out).unwrap();
        };
        let (mut secret, mut cek, mut nonce) = ([0u8; 32], [0u8; 16], [0u8; 12]);
        derive(
            &[9; 16],
            shared.raw_secret_bytes().as_ref(),
            &info,
            &mut secret,
        );
        derive(salt, &secret, b"Content-Encoding: aes128gcm\0", &mut cek);
        derive(salt, &secret, b"Content-Encoding: nonce\0", &mut nonce);
        let cipher = Aes128Gcm::new((&cek).into());
        let mut opened = cipher.decrypt((&nonce).into(), sealed).unwrap();
        assert_eq!(opened.pop(), Some(2), "the end mark");
        serde_json::from_slice(&opened).unwrap()
    }

    #[tokio::test]
    async fn a_signed_in_phone_gets_unreadable_content_and_a_signed_out_one_nothing() {
        let (_dir, push, logins, login, mut expo) = signed_in_phone().await;
        let phone = push.store.get(PHONE).await.unwrap();
        let client = super::super::push_send::build_client().unwrap();
        let payload = json!({"title": "Claude is waiting", "body": "rm notes.txt",
            "url": "https://aoe.example.test/session/s-1", "tag": "session-s-1"});

        let (outcome, (path, message)) = tokio::join!(
            deliver(&push, &logins, &client, &phone, &payload, 60),
            expo.answer(200, json!({"data": {"status": "ok", "id": "ticket"}}))
        );
        assert_eq!(outcome, SendOutcome::Delivered);
        assert_eq!(path, "/send");
        assert_eq!(message["to"], "ExponentPushToken[example]");
        assert_eq!(message["title"], "aoe");
        assert_eq!(
            (&message["ttl"], &message["mutableContent"]),
            (&json!(60), &json!(true))
        );
        assert_eq!(message["data"]["key"], device_id(&phone.p256dh));
        assert_eq!(open(&message["data"]["message"]), payload);
        let sent = message.to_string();
        for private in ["Claude", "notes.txt", "aoe.example", "session-s-1"] {
            assert!(!sent.contains(private), "{private} is readable");
        }

        logins.invalidate_session(&login).await;
        let outcome = deliver(&push, &logins, &client, &phone, &payload, 60).await;
        assert_eq!(outcome, SendOutcome::Gone);
        assert!(expo.0.try_recv().is_err(), "sent after the sign-out");
    }

    #[test]
    fn content_too_big_with_its_buttons_goes_without_them() {
        let payload = |body: usize, token: usize| json!({"body": "b".repeat(body), "actions": [{"token": "t".repeat(token)}]});
        let sent = |payload| {
            content(&mut { payload })
                .unwrap()
                .map(|c| String::from_utf8(c).unwrap())
        };
        assert!(sent(payload(100, 100)).unwrap().contains("actions"));
        let bare = sent(payload(100, MAX_CONTENT_BYTES)).unwrap();
        assert!(bare.contains("bbb") && !bare.contains("actions"));
        assert_eq!(sent(payload(MAX_CONTENT_BYTES, 100)), None);

        let mut numbered = payload(100, MAX_CONTENT_BYTES - 140);
        numbered["badge"] = json!(3);
        numbered["badgeAt"] = json!(1_767_000_000_000_i64);
        let kept = sent(numbered).unwrap();
        assert!(kept.contains("actions") && !kept.contains("badge"));
    }

    /// A signed-in phone on a running Daemon with one waiting Session.
    struct NumberedPhone {
        expo: FakeExpo,
        state: Arc<crate::server::AppState>,
        push: Arc<PushState>,
        client: reqwest::Client,
        _dir: tempfile::TempDir,
        _home: crate::session::test_support::AppDirGuard,
    }

    fn taken() -> Value {
        json!({"data": {"status": "ok", "id": "ticket"}})
    }

    impl NumberedPhone {
        async fn start(takes_silent: bool) -> Self {
            let _home = crate::session::test_support::isolate_app_dir();
            let (_dir, push, logins, _login, expo) = signed_in_phone().await;
            let mut phone = push.store.get(PHONE).await.unwrap();
            phone.silent = Some(takes_silent);
            push.store.upsert(phone).await.unwrap();
            let push = Arc::new(push);
            let mut waits = crate::session::Instance::new("s", "/tmp");
            waits.status = crate::session::Status::Waiting;
            let state = crate::server::test_support::build_test_app_state_configured(
                vec![waits],
                |state| {
                    state.push = Some(push.clone());
                    state.login_manager = Arc::new(logins);
                },
            );
            push.expo.state.set(Arc::downgrade(&state)).unwrap();
            Self {
                expo,
                state,
                push,
                client: super::super::push_send::build_client().unwrap(),
                _dir,
                _home,
            }
        }

        fn minute(&self, minute: u64) -> Instant {
            self.push.expo.started + Duration::from_secs(minute * 60)
        }

        /// The silent message that goes out so many minutes after the start, if one does.
        async fn silent_message(&mut self, minute: u64) -> Option<Value> {
            let now = self.minute(minute);
            let round = send_numbers(&self.state, &self.push, &self.client, now);
            tokio::pin!(round);
            tokio::select! {
                () = &mut round => None,
                (_, message) = self.expo.answer(200, taken()) => {
                    round.await;
                    Some(message)
                }
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_phone_that_takes_silent_messages_learns_the_number_but_not_too_often() {
        use crate::session::Status;
        for takes in [true, false] {
            let mut phone = NumberedPhone::start(takes).await;
            let row = phone.push.store.get(PHONE).await.unwrap();
            let logins = &phone.state.login_manager;
            let payload = json!({"title": "Waiting", "tag": "session-s"});
            let (_, (_, message)) = tokio::join!(
                deliver(&phone.push, logins, &phone.client, &row, &payload, 60),
                phone.expo.answer(200, taken())
            );
            let badge = open(&message["data"]["message"])["badge"].clone();
            assert_eq!(badge, if takes { json!(1) } else { Value::Null });

            // Each step is a status, minutes since the start, and the number that goes out.
            for (status, minute, sent) in [
                (Status::Waiting, 30, None), // the notification brought it
                (Status::Running, 31, None),
                (Status::Running, 32, Some(0)),
                (Status::Waiting, 33, None),
                (Status::Waiting, 51, None),
                (Status::Waiting, 52, Some(1)),
                (Status::Waiting, 90, None),
                // Back to the number sent last: the page may have told the app the 0.
                (Status::Running, 91, None),
                (Status::Waiting, 92, Some(1)),
            ] {
                phone.state.instances.write().await[0].status = status;
                phone.state.runtime.publish(&phone.state).await.unwrap();
                let message = phone.silent_message(minute).await;
                let badge = message.as_ref().map(|message| {
                    assert_eq!(message["contentAvailable"], true);
                    assert!(message.get("title").is_none(), "{message}");
                    open(&message["data"]["message"])["badge"].clone()
                });
                let sent = sent.filter(|_| takes).map(|count: u64| json!(count));
                assert_eq!(badge, sent, "at {minute}");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_number_that_apple_refused_goes_out_again() {
        let mut phone = NumberedPhone::start(true).await;
        assert!(phone.silent_message(20).await.is_none());
        assert!(phone.silent_message(21).await.is_some());
        assert!(phone.silent_message(50).await.is_none(), "it is known");

        let refused = json!({"status": "error", "details": {"error": "MessageRateExceeded"}});
        let now = phone.minute(60);
        let (checked, _) = tokio::join!(
            check_receipts(&phone.push, &phone.client, now),
            phone.expo.answer(200, json!({"data": {"ticket": refused}}))
        );
        checked.unwrap();
        assert!(phone.silent_message(61).await.is_none());
        assert!(phone.silent_message(62).await.is_some());
    }

    #[test]
    fn only_expos_word_about_the_phone_counts_as_gone() {
        use SendOutcome::*;
        let error = |code| json!({"data": {"status": "error", "details": {"error": code}}});
        let cases = [
            (
                200,
                json!({"data": {"status": "ok", "id": "ticket"}}),
                Delivered,
            ),
            (200, error("DeviceNotRegistered"), Gone),
            (200, error("InvalidCredentials"), Rejected),
            (200, error("MessageRateExceeded"), Failed),
            (200, Value::Null, Failed),
            (404, Value::Null, Rejected),
            (410, Value::Null, Rejected),
            (413, Value::Null, TooLarge),
            (429, Value::Null, Failed),
            (503, Value::Null, Failed),
        ];
        for (status, reply, want) in cases {
            assert_eq!(classify(status, &reply), want, "{status} {reply}");
        }
    }

    #[tokio::test]
    async fn a_phone_whose_expo_hangs_does_not_hold_up_a_browser() {
        let (_dir, push, logins, _login, mut expo) = signed_in_phone().await;
        let phone = push.store.get(PHONE).await.unwrap();
        let mut browser = phone.clone();
        browser.endpoint = format!("{}/browser", push.expo.service);
        push.store.upsert(browser.clone()).await.unwrap();
        let browser = push.store.get(&browser.endpoint).await.unwrap();
        let client = super::super::push_send::build_client().unwrap();

        let payload = json!({"tag": "session-s-1"});
        let messages = vec![(phone, payload.clone()), (browser, payload)];
        tokio::join!(
            deliver_all(&push, &logins, &client, messages, 60, false),
            async {
                // Neither is answered before both have arrived.
                let (first, second) = (expo.next().await, expo.next().await);
                let mut paths = [first.0, second.0];
                paths.sort();
                assert_eq!(paths, ["/browser", "/send"]);
                for answer in [first.2, second.2] {
                    answer
                        .send((200, json!({"data": {"status": "ok"}})))
                        .unwrap();
                }
            }
        );
    }

    #[tokio::test]
    async fn a_second_try_goes_only_to_a_signed_in_phone_while_it_may() {
        for (signs_out, stops, cleared, may, want) in [
            (false, false, 6, true, SendOutcome::Delivered),
            (true, false, 6, true, SendOutcome::Gone),
            (false, true, 6, true, SendOutcome::Failed),
            (false, false, 7, true, SendOutcome::Failed),
            (false, false, 6, false, SendOutcome::Failed),
        ] {
            let (_dir, push, logins, login, mut expo) = signed_in_phone().await;
            let phone = push.store.get(PHONE).await.unwrap();
            let client = super::super::push_send::build_client().unwrap();
            let payload = json!({"tag": "session-s-1", "seq": 7});
            let may = std::future::ready(may);
            let (outcome, ()) = tokio::join!(
                deliver_while(&push, &logins, &client, &phone, &payload, 60, may),
                async {
                    let (.., answer) = expo.next().await;
                    if signs_out {
                        logins.invalidate_session(&login).await;
                    }
                    if stops {
                        push.expo.shutdown.cancel();
                    }
                    push.take_shown("session-s-1", cleared);
                    answer.send((503, Value::Null)).unwrap();
                    if want == SendOutcome::Delivered {
                        expo.answer(200, json!({"data": {"status": "ok", "id": "ticket"}}))
                            .await;
                    }
                }
            );
            assert_eq!(outcome, want);
            let cleared = json!({"tag": "session-s-1", "seq": cleared});
            let withdrawn = deliver(&push, &logins, &client, &phone, &cleared, 60).await;
            assert_eq!(withdrawn, SendOutcome::Failed);
            assert!(expo.0.try_recv().is_err(), "one more try too many");
        }
    }

    #[tokio::test]
    async fn an_older_message_does_not_follow_a_newer_one_about_the_same_thing() {
        let (_dir, push, logins, _login, mut expo) = signed_in_phone().await;
        let phone = push.store.get(PHONE).await.unwrap();
        let client = super::super::push_send::build_client().unwrap();
        let [older, newer] = [1, 2].map(|seq| json!({"tag": "plugin-desks-card", "seq": seq}));
        let send = |message| deliver(&push, &logins, &client, &phone, message, 60);
        let (first, second) = tokio::join!(send(&older), async {
            let (.., fault) = expo.next().await;
            let ok = json!({"data": {"status": "ok", "id": "ticket"}});
            let (sent, _) = tokio::join!(send(&newer), expo.answer(200, ok));
            fault.send((503, Value::Null)).unwrap();
            sent
        });
        assert_eq!(
            (first, second),
            (SendOutcome::Failed, SendOutcome::Delivered)
        );
        assert_eq!(send(&older).await, SendOutcome::Failed);
        assert!(expo.0.try_recv().is_err(), "the older one went out again");
    }

    /// Expo refuses the second message while the first still waits for its answer.
    #[tokio::test]
    async fn a_send_that_ends_later_does_not_replace_the_retirement() {
        let gone = json!({"status": "error", "details": {"error": "DeviceNotRegistered"}});
        for (status, reply) in [(200, json!({"data": {"status": "ok"}})), (400, Value::Null)] {
            let (_dir, push, logins, _login, mut expo) = signed_in_phone().await;
            let phone = push.store.get(PHONE).await.unwrap();
            let client = super::super::push_send::build_client().unwrap();
            let [first, second] = ["a", "b"].map(|tag| json!({ "tag": tag }));
            let send = |message| deliver(&push, &logins, &client, &phone, message, 60);
            tokio::join!(send(&first), async {
                let (.., late) = expo.next().await;
                let refused = json!({ "data": gone });
                let (outcome, _) = tokio::join!(send(&second), expo.answer(200, refused));
                assert_eq!(outcome, SendOutcome::Gone);
                late.send((status, reply)).unwrap();
            });
            let noted = push.store.delivery(PHONE).unwrap();
            assert_eq!(noted.last_failure, Some("gone"), "{status}");
            assert_eq!(noted.last_success_at, None);
        }
    }

    #[tokio::test]
    async fn a_phone_whose_app_is_gone_is_removed_unless_it_signed_up_again() {
        for (code, signs_up_again, stays, failure) in [
            ("DeviceNotRegistered", false, false, Some("gone")),
            ("DeviceNotRegistered", true, true, None),
            ("InvalidCredentials", false, true, Some("rejected")),
        ] {
            let (_dir, push, logins, _login, mut expo) = signed_in_phone().await;
            let phone = push.store.get(PHONE).await.unwrap();
            let client = super::super::push_send::build_client().unwrap();
            let payload = json!({"tag": "session-s-1"});
            tokio::join!(
                deliver(&push, &logins, &client, &phone, &payload, 60),
                expo.answer(200, json!({"data": {"status": "ok", "id": "ticket"}}))
            );
            if signs_up_again {
                let mut again = phone.clone();
                again.auth = b64url(&[8; 16]);
                push.store.upsert(again).await.unwrap();
            }

            let later = Instant::now() + RECEIPT_AFTER;
            let error = json!({"status": "error", "details": {"error": code}});
            let (checked, (path, body)) = tokio::join!(
                check_receipts(&push, &client, later),
                expo.answer(200, json!({"data": {"ticket": error}}))
            );
            checked.unwrap();
            let asked = json!({"ids": ["ticket"]});
            assert_eq!((path.as_str(), body), ("/getReceipts", asked));
            assert_eq!(push.store.get(PHONE).await.is_some(), stays);
            let noted = || push.store.delivery(PHONE).and_then(|d| d.last_failure);
            assert_eq!(noted(), failure);
        }
    }
}
