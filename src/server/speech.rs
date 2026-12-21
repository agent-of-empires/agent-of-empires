//! The connection to the user's Speech server: where it is stored, how it is found, and how a
//! recording becomes text.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{header, multipart, RequestBuilder, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::daemon::ApiErrorCode;
use crate::util::secure_store::{check_path_security, write_private};

/// Five minutes of 16 kHz mono WAV, rounded up.
pub(crate) const MAX_WAV_BYTES: usize = 10 * 1024 * 1024;
/// The port of the server the setup instructions start.
const DEFAULT_PORT: u16 = 8090;
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_ANSWER_BYTES: usize = 1024 * 1024;
const MAX_HINTS: usize = 100;
const MAX_HINT_CHARS: usize = 50;
const MAX_HINTS_CHARS: usize = 1000;
/// ElevenLabs refuses a longer one.
const ELEVENLABS_HINT_WORDS: usize = 5;
/// Words developers say that speech models often get wrong, sent after the Client's own. A few
/// more do no harm; hundreds do.
const COMMON_WORDS: &[&str] = &[
    "aoe",
    "worktree",
    "rebase",
    "tmux",
    "pull request",
    "PR",
    "commit",
    "merge",
    "branch",
    "Clippy",
    "cargo",
    "npm",
    "GitHub",
    "CI",
    "README",
];

/// A draft and a final text at a time; more would only queue up in the Speech server.
static SLOTS: Semaphore = Semaphore::const_new(2);
/// Those two and four that wait for them, since each holds its recording in memory.
static ADMITTED: Semaphore = Semaphore::const_new(6);
/// Counts changes to the stored connection, so one under test cannot undo a newer change.
static CHANGES: parking_lot::Mutex<u64> = parking_lot::Mutex::new(0);

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Own,
    Openai,
    Elevenlabs,
    Xai,
}

/// What a Client needs to offer a provider, and what the Daemon needs to reach it.
#[derive(Serialize)]
pub struct CloudProvider {
    id: Provider,
    name: &'static str,
    /// Where the user gets a key.
    keys_at: &'static str,
    /// What it costs beyond other providers, for the setup to say.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
    #[serde(skip)]
    address: &'static str,
    #[serde(skip)]
    model: &'static str,
}

pub const CLOUD_PROVIDERS: &[CloudProvider] = &[
    CloudProvider {
        id: Provider::Openai,
        name: "OpenAI",
        keys_at: "platform.openai.com",
        note: None,
        address: "https://api.openai.com",
        model: "gpt-transcribe",
    },
    CloudProvider {
        id: Provider::Elevenlabs,
        name: "ElevenLabs",
        keys_at: "elevenlabs.io",
        note: Some(
            "ElevenLabs charges about a quarter more, since aoe also sends it words to expect.",
        ),
        address: "https://api.elevenlabs.io",
        model: "scribe_v3",
    },
    CloudProvider {
        id: Provider::Xai,
        name: "xAI",
        keys_at: "console.x.ai",
        note: None,
        address: "https://api.grok.com",
        model: "grok-voice-transcribe-2.0",
    },
];

/// No `Debug`, so a key cannot reach a log by accident.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SignIn {
    #[default]
    None,
    Key {
        key: String,
    },
    Basic {
        user: String,
        password: String,
    },
    Header {
        name: String,
        value: String,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Connection {
    pub provider: Provider,
    /// Everything before `/v1`.
    pub address: String,
    pub model: String,
    pub sign_in: SignIn,
}

impl Connection {
    /// Whether a Client may send the words still being said about every second. A cloud provider
    /// bills each second it hears, so it hears each one once.
    pub fn live_drafts(&self) -> bool {
        self.provider == Provider::Own
    }
}

#[derive(Deserialize)]
pub struct ConnectRequest {
    pub provider: Provider,
    /// Own server only, as the user typed it.
    #[serde(default)]
    pub address: String,
    /// Absent picks one the server lists.
    pub model: Option<String>,
    /// Absent keeps the saved sign-in while provider and address stay the same.
    pub sign_in: Option<SignIn>,
}

pub struct SpeechError {
    pub code: ApiErrorCode,
    pub message: String,
}

impl SpeechError {
    fn new(code: ApiErrorCode, message: impl Into<String>) -> Self {
        let message = message.into();
        Self { code, message }
    }

    fn unreachable() -> Self {
        Self::new(
            ApiErrorCode::SpeechUnreachable,
            "The speech server does not answer. Is it running?",
        )
    }

    fn sign_in(given: &SignIn) -> Self {
        Self::new(
            ApiErrorCode::SpeechSignInRefused,
            match given {
                SignIn::None => "The speech server wants a key",
                SignIn::Key { .. } => "The speech server refused this key",
                SignIn::Basic { .. } | SignIn::Header { .. } => {
                    "The speech server refused this sign-in"
                }
            },
        )
    }

    fn status(status: StatusCode) -> Self {
        Self::new(
            ApiErrorCode::SpeechFailed,
            format!("The speech server answered with {status}"),
        )
    }

    fn not_a_speech_server() -> Self {
        Self::new(
            ApiErrorCode::SpeechFailed,
            "Something answers there, but not as a speech server",
        )
    }
}

fn store_path() -> anyhow::Result<PathBuf> {
    Ok(crate::session::get_app_dir()?.join("speech.json"))
}

pub fn load() -> anyhow::Result<Option<Connection>> {
    let path = store_path()?;
    check_path_security(&path)?;
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn changes() -> u64 {
    *CHANGES.lock()
}

/// Saves unless the stored connection changed after `seen`. Returns whether it did save.
pub fn save(connection: &Connection, seen: u64) -> anyhow::Result<bool> {
    let mut changes = CHANGES.lock();
    if *changes != seen {
        return Ok(false);
    }
    write_private(&store_path()?, &serde_json::to_vec_pretty(connection)?)?;
    *changes += 1;
    Ok(true)
}

pub fn forget() -> anyhow::Result<()> {
    let mut changes = CHANGES.lock();
    *changes += 1;
    match std::fs::remove_file(store_path()?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Tries the connection before anyone relies on it. Returns it with the seconds the test took.
pub async fn connect(
    request: ConnectRequest,
    saved: Option<Connection>,
) -> Result<(Connection, f64), SpeechError> {
    let saved = saved.filter(|saved| saved.provider == request.provider);
    let sign_in_for = |address: &str| match &request.sign_in {
        Some(sign_in) => sign_in.clone(),
        None => saved
            .as_ref()
            .filter(|saved| saved.address == address)
            .map(|saved| saved.sign_in.clone())
            .unwrap_or_default(),
    };
    let cloud = CLOUD_PROVIDERS
        .iter()
        .find(|cloud| cloud.id == request.provider);
    let connection = match cloud {
        Some(cloud) => Connection {
            provider: cloud.id,
            sign_in: sign_in_for(cloud.address),
            model: request.model.unwrap_or_else(|| cloud.model.into()),
            address: cloud.address.into(),
        },
        None => find(&request.address, request.model, sign_in_for).await?,
    };
    let started = Instant::now();
    transcribe(&connection, silence(), &[]).await?;
    Ok((connection, started.elapsed().as_secs_f64()))
}

/// The first address that answers like a Speech server.
async fn find(
    typed: &str,
    model: Option<String>,
    sign_in_for: impl Fn(&str) -> SignIn,
) -> Result<Connection, SpeechError> {
    let mut failure = SpeechError::unreachable();
    for address in candidates(typed)? {
        let mut connection = Connection {
            provider: Provider::Own,
            sign_in: sign_in_for(&address),
            model: String::new(),
            address,
        };
        match models(&connection).await {
            Ok(listed) => {
                connection.model = match model {
                    Some(model) => model,
                    None => pick(listed).ok_or_else(SpeechError::not_a_speech_server)?,
                };
                return Ok(connection);
            }
            Err(e) if e.code == ApiErrorCode::SpeechSignInRefused => return Err(e),
            Err(e) if e.code == ApiErrorCode::SpeechUnreachable => {}
            Err(e) => failure = e,
        }
    }
    Err(failure)
}

/// A server with language models beside the speech model lists them all.
fn pick(listed: Vec<String>) -> Option<String> {
    const SPEECH: [&str; 5] = ["asr", "whisper", "parakeet", "transcribe", "voxtral"];
    let speech = listed.iter().position(|model| {
        let model = model.to_lowercase();
        SPEECH.iter().any(|name| model.contains(name))
    });
    listed.into_iter().nth(speech.unwrap_or(0))
}

/// The addresses a typed one can mean, without `/v1` and without a trailing slash.
fn candidates(typed: &str) -> Result<Vec<String>, SpeechError> {
    let refused = |message: &str| SpeechError::new(ApiErrorCode::SpeechAddressRefused, message);
    let invalid = || refused("This is not an address");
    let typed = typed.trim().trim_end_matches('/');
    let typed = typed
        .strip_suffix("/v1/audio/transcriptions")
        .unwrap_or(typed);
    let typed = typed.strip_suffix("/v1").unwrap_or(typed);
    let parse = |text: &str| {
        Url::parse(text)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .filter(|url| url.username().is_empty() && url.password().is_none())
            .filter(|url| url.query().is_none() && url.fragment().is_none())
            .ok_or_else(invalid)
    };
    let clean = |url: Url| url.as_str().trim_end_matches('/').to_string();

    if typed.contains("://") {
        let url = parse(typed)?;
        if url.scheme() == "http" && !is_private(&url) {
            return Err(refused("An address on the internet needs https"));
        }
        return Ok(vec![clean(url)]);
    }
    let https = parse(&format!("https://{typed}"))?;
    let http = parse(&format!("http://{typed}"))?;
    if !is_private(&http) {
        return Ok(vec![clean(https)]);
    }
    // `port()` is also empty for a typed `:80` or `:443`, which the plain forms below cover.
    if http.port().is_some() || https.port().is_some() {
        return Ok(vec![clean(http), clean(https)]);
    }
    let mut ours = http.clone();
    ours.set_port(Some(DEFAULT_PORT)).map_err(|()| invalid())?;
    Ok(vec![clean(ours), clean(https), clean(http)])
}

/// Whether plain `http` may carry a key there: this computer, a private network or a tailnet.
/// A name is judged as it is written, and [`PrivateOnly`] holds it to that when it resolves.
fn is_private(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    match host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        Ok(ip) => is_private_ip(ip),
        Err(_) => {
            !host.contains('.')
                || [".local", ".lan", ".internal", ".home.arpa", ".ts.net"]
                    .iter()
                    .any(|suffix| host.ends_with(suffix))
        }
    }
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback() || ip.is_private() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    }
}

/// Leaves only private addresses to connect to, so plain `http` cannot reach the internet.
pub(super) struct PrivateOnly;

impl Resolve for PrivateOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let mut found: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            found.retain(|address| is_private_ip(address.ip()));
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

fn client(address: &str) -> Result<reqwest::Client, SpeechError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(PROBE_TIMEOUT);
    if Url::parse(address).is_ok_and(|url| is_private(&url)) {
        builder = builder.no_proxy();
    }
    if address.starts_with("http://") {
        builder = builder.dns_resolver(Arc::new(PrivateOnly));
    }
    builder
        .build()
        .map_err(|_| SpeechError::new(ApiErrorCode::SpeechFailed, "No HTTP client"))
}

fn signed(request: RequestBuilder, connection: &Connection) -> Result<RequestBuilder, SpeechError> {
    let sign_in = &connection.sign_in;
    let secret = |value: String| {
        let mut value =
            header::HeaderValue::from_str(&value).map_err(|_| SpeechError::sign_in(sign_in))?;
        value.set_sensitive(true);
        Ok::<_, SpeechError>(value)
    };
    Ok(match sign_in {
        SignIn::None => request,
        SignIn::Key { key } if connection.provider == Provider::Elevenlabs => {
            request.header("xi-api-key", secret(key.trim().to_string())?)
        }
        SignIn::Key { key } => request.header(
            header::AUTHORIZATION,
            secret(format!("Bearer {}", key.trim()))?,
        ),
        SignIn::Basic { user, password } => {
            let pair =
                base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            request.header(header::AUTHORIZATION, secret(format!("Basic {pair}"))?)
        }
        SignIn::Header { name, value } => {
            let name = header::HeaderName::from_bytes(name.trim().as_bytes())
                .map_err(|_| SpeechError::sign_in(sign_in))?;
            request.header(name, secret(value.trim().to_string())?)
        }
    })
}

async fn answer<T: serde::de::DeserializeOwned>(
    request: RequestBuilder,
    connection: &Connection,
) -> Result<T, SpeechError> {
    let response = signed(request, connection)?
        .send()
        .await
        .map_err(|_| SpeechError::unreachable())?;
    let status = response.status();
    let refused = match status {
        _ if status.is_success() => {
            return serde_json::from_slice(&body_of(response).await?)
                .map_err(|_| SpeechError::not_a_speech_server());
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => true,
        // xAI answers a wrong key with "Incorrect API key provided".
        StatusCode::BAD_REQUEST if connection.provider == Provider::Xai => body_of(response)
            .await
            .is_ok_and(|body| String::from_utf8_lossy(&body).contains("API key")),
        _ => false,
    };
    Err(if refused {
        SpeechError::sign_in(&connection.sign_in)
    } else {
        SpeechError::status(status)
    })
}

async fn body_of(mut response: reqwest::Response) -> Result<Vec<u8>, SpeechError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| SpeechError::unreachable())?
    {
        if body.len() + chunk.len() > MAX_ANSWER_BYTES {
            return Err(SpeechError::not_a_speech_server());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub async fn models(connection: &Connection) -> Result<Vec<String>, SpeechError> {
    #[derive(Deserialize)]
    struct Model {
        id: String,
    }
    #[derive(Deserialize)]
    struct Models {
        data: Vec<Model>,
    }
    let request = client(&connection.address)?
        .get(format!("{}/v1/models", connection.address))
        .timeout(PROBE_TIMEOUT);
    let listed: Models = answer(request, connection).await?;
    Ok(listed.data.into_iter().map(|model| model.id).collect())
}

/// A server this computer already runs. Asked without a sign-in, and nowhere else.
pub async fn local_server() -> Option<String> {
    let address = format!("http://127.0.0.1:{DEFAULT_PORT}");
    let connection = Connection {
        provider: Provider::Own,
        address: address.clone(),
        model: String::new(),
        sign_in: SignIn::None,
    };
    match models(&connection).await {
        Ok(_) => Some(address),
        Err(e) if e.code == ApiErrorCode::SpeechSignInRefused => Some(address),
        Err(_) => None,
    }
}

pub async fn transcribe(
    connection: &Connection,
    wav: Vec<u8>,
    hints: &[String],
) -> Result<String, SpeechError> {
    #[derive(Deserialize)]
    struct Transcript {
        text: String,
    }
    let _admitted = ADMITTED.try_acquire().map_err(|_| {
        SpeechError::new(
            ApiErrorCode::SpeechBusy,
            "The speech server is still busy with earlier recordings",
        )
    })?;
    let _slot = SLOTS
        .acquire()
        .await
        .map_err(|_| SpeechError::unreachable())?;
    let model = connection.model.clone();
    let form = multipart::Form::new();
    let each = |form: multipart::Form, field: &'static str| {
        hints
            .iter()
            .fold(form, |form, hint| form.text(field, hint.clone()))
    };
    let (path, form) = match connection.provider {
        Provider::Own => {
            let form = form.text("model", model).text("response_format", "json");
            let form = match hints {
                [] => form,
                _ => form.text("prompt", hints.join(", ")),
            };
            ("/v1/audio/transcriptions", form)
        }
        Provider::Openai => {
            let form = form.text("model", model).text("response_format", "json");
            ("/v1/audio/transcriptions", each(form, "keywords[]"))
        }
        Provider::Elevenlabs => {
            // Without `tag_audio_events=false` the text gains words like "(coughs)".
            let mut form = form
                .text("model_id", model)
                .text("tag_audio_events", "false");
            for hint in hints {
                let words: Vec<_> = hint.split(' ').take(ELEVENLABS_HINT_WORDS).collect();
                form = form.text("keyterms", words.join(" "));
            }
            ("/v1/speech-to-text", form)
        }
        Provider::Xai => ("/v1/stt", each(form.text("model", model), "keyterm")),
    };
    let file = multipart::Part::bytes(wav)
        .file_name("speech.wav")
        .mime_str("audio/wav")
        .map_err(|_| SpeechError::new(ApiErrorCode::SpeechFailed, "No request"))?;
    let request = client(&connection.address)?
        .post(format!("{}{path}", connection.address))
        .timeout(TRANSCRIBE_TIMEOUT)
        // xAI ignores fields after the file.
        .multipart(form.part("file", file));
    let transcript: Transcript = answer(request, connection).await?;
    Ok(transcript.text.trim().to_string())
}

/// Hints come from what is on screen, such as the title of somebody's pull request, followed by
/// the common words. The first spelling of a word wins.
pub fn clean_hints(text: &str) -> Vec<String> {
    let mut total = 0;
    let mut seen = std::collections::HashSet::new();
    text.lines()
        .chain(COMMON_WORDS.iter().copied())
        .map(|line| {
            let kept: String = line
                .chars()
                .map(|c| {
                    // ElevenLabs refuses `<>[]{}\`; `|` is part of Whisper's control tokens.
                    if c.is_control() || "<>[]{}|\\".contains(c) {
                        ' '
                    } else {
                        c
                    }
                })
                .collect();
            let words = kept.split_whitespace().collect::<Vec<_>>().join(" ");
            words.chars().take(MAX_HINT_CHARS).collect::<String>()
        })
        .filter(|hint| !hint.is_empty() && seen.insert(hint.to_lowercase()))
        .take(MAX_HINTS)
        .take_while(|hint| {
            total += hint.chars().count();
            total <= MAX_HINTS_CHARS
        })
        .collect()
}

/// One second of 16 kHz mono WAV.
fn silence() -> Vec<u8> {
    const RATE: u32 = 16_000;
    const DATA: u32 = RATE * 2;
    let mut wav = Vec::with_capacity(44 + DATA as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + DATA).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&DATA.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&DATA.to_le_bytes());
    wav.resize(44 + DATA as usize, 0);
    wav
}
