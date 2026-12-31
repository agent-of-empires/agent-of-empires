//! What differs between speech providers, one strategy each. The rest of `speech` asks the
//! connection's strategy and never checks which provider it is.

use reqwest::header::{self, HeaderName};
use reqwest::{multipart, StatusCode};
use serde::Serialize;

use super::Provider;

/// ElevenLabs refuses a longer one.
const ELEVENLABS_HINT_WORDS: usize = 5;

/// A provider aoe reaches at a fixed address, and what a Client shows for it.
#[derive(Serialize)]
pub struct Cloud {
    pub name: &'static str,
    /// Where the user gets a key.
    pub keys_at: &'static str,
    /// What it costs beyond other providers, for the setup to say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
    #[serde(skip)]
    pub address: &'static str,
    #[serde(skip)]
    pub model: &'static str,
}

pub trait Strategy: Sync {
    /// `None` for a server the user runs, found by its address.
    fn cloud(&self) -> Option<&'static Cloud> {
        None
    }

    /// Whether a Client may send the words still being said about every second. A cloud provider
    /// bills each second it hears, so it hears each one once.
    fn live_drafts(&self) -> bool {
        false
    }

    /// Whether My words apply. They may name private things, so no cloud provider gets them.
    fn my_words(&self) -> bool {
        false
    }

    /// Whether it lists its models; a cloud provider has the one aoe picked.
    fn lists_models(&self) -> bool {
        false
    }

    /// The header that carries a key.
    fn key_header(&self, key: &str) -> (HeaderName, String) {
        (header::AUTHORIZATION, format!("Bearer {key}"))
    }

    /// The path and the fields of a transcription, before the recording.
    fn transcription(&self, model: String, hints: &[String]) -> (&'static str, multipart::Form);

    /// The words that say the key is wrong in an answer with this status; 401 and 403 need none.
    fn key_refusal(&self, _status: StatusCode) -> Option<&'static str> {
        None
    }
}

impl Provider {
    pub const ALL: [Provider; 4] = [
        Provider::Own,
        Provider::Openai,
        Provider::Elevenlabs,
        Provider::Xai,
    ];

    pub fn strategy(self) -> &'static dyn Strategy {
        match self {
            Provider::Own => &Own,
            Provider::Openai => &Openai,
            Provider::Elevenlabs => &Elevenlabs,
            Provider::Xai => &Xai,
        }
    }
}

static OPENAI: Cloud = Cloud {
    name: "OpenAI",
    keys_at: "platform.openai.com",
    note: None,
    address: "https://api.openai.com",
    model: "gpt-transcribe",
};

static ELEVENLABS: Cloud = Cloud {
    name: "ElevenLabs",
    keys_at: "elevenlabs.io",
    note: Some("ElevenLabs charges about a quarter more, since aoe also sends it words to expect."),
    address: "https://api.elevenlabs.io",
    model: "scribe_v3",
};

static XAI: Cloud = Cloud {
    name: "xAI",
    keys_at: "console.x.ai",
    note: None,
    address: "https://api.grok.com",
    model: "grok-voice-transcribe-2.0",
};

fn each(form: multipart::Form, field: &'static str, hints: &[String]) -> multipart::Form {
    hints
        .iter()
        .fold(form, |form, hint| form.text(field, hint.clone()))
}

/// An OpenAI-compatible server the user runs, such as llama.cpp or whisper.cpp.
struct Own;

impl Strategy for Own {
    fn live_drafts(&self) -> bool {
        true
    }

    fn my_words(&self) -> bool {
        true
    }

    fn lists_models(&self) -> bool {
        true
    }

    fn transcription(&self, model: String, hints: &[String]) -> (&'static str, multipart::Form) {
        let form = multipart::Form::new()
            .text("model", model)
            .text("response_format", "json");
        let form = match hints {
            [] => form,
            _ => form.text("prompt", hints.join(", ")),
        };
        ("/v1/audio/transcriptions", form)
    }
}

struct Openai;

impl Strategy for Openai {
    fn cloud(&self) -> Option<&'static Cloud> {
        Some(&OPENAI)
    }

    fn transcription(&self, model: String, hints: &[String]) -> (&'static str, multipart::Form) {
        let form = multipart::Form::new()
            .text("model", model)
            .text("response_format", "json");
        ("/v1/audio/transcriptions", each(form, "keywords[]", hints))
    }
}

struct Elevenlabs;

impl Strategy for Elevenlabs {
    fn cloud(&self) -> Option<&'static Cloud> {
        Some(&ELEVENLABS)
    }

    fn key_header(&self, key: &str) -> (HeaderName, String) {
        (HeaderName::from_static("xi-api-key"), key.to_string())
    }

    fn transcription(&self, model: String, hints: &[String]) -> (&'static str, multipart::Form) {
        // Without `tag_audio_events=false` the text gains words like "(coughs)".
        let form = multipart::Form::new()
            .text("model_id", model)
            .text("tag_audio_events", "false");
        let form = hints.iter().fold(form, |form, hint| {
            let words: Vec<_> = hint.split(' ').take(ELEVENLABS_HINT_WORDS).collect();
            form.text("keyterms", words.join(" "))
        });
        ("/v1/speech-to-text", form)
    }
}

struct Xai;

impl Strategy for Xai {
    fn cloud(&self) -> Option<&'static Cloud> {
        Some(&XAI)
    }

    fn transcription(&self, model: String, hints: &[String]) -> (&'static str, multipart::Form) {
        let form = multipart::Form::new().text("model", model);
        ("/v1/stt", each(form, "keyterm", hints))
    }

    /// xAI answers a wrong key with a 400 that says "Incorrect API key provided".
    fn key_refusal(&self, status: StatusCode) -> Option<&'static str> {
        (status == StatusCode::BAD_REQUEST).then_some("API key")
    }
}
