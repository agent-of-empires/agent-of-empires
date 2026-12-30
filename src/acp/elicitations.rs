//! Form- and URL-mode ACP elicitation, normalized for the structured view.

use std::collections::{BTreeMap, BTreeSet};

use crate::time::Timestamp;
use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, CreateElicitationResponse, ElicitationAcceptAction,
    ElicitationAction, ElicitationContentValue, ElicitationMode, ElicitationPropertySchema,
    ElicitationSchema, ElicitationScope, EnumOption, MultiSelectItems, StringFormat,
};
use agent_client_protocol::{JsonRpcMessage, JsonRpcRequest, UntypedMessage};
use serde::{Deserialize, Serialize};

use super::aoe_meta;
use super::approvals::Nonce;

/// An `elicitation/create` request plus the order its form lists the fields in,
/// which the SDK's sorted property map drops.
#[derive(Debug, Clone)]
pub struct ElicitationRequest {
    pub request: CreateElicitationRequest,
    pub field_order: Vec<String>,
}

impl JsonRpcMessage for ElicitationRequest {
    fn matches_method(method: &str) -> bool {
        CreateElicitationRequest::matches_method(method)
    }

    fn method(&self) -> &str {
        self.request.method()
    }

    fn to_untyped_message(&self) -> agent_client_protocol::Result<UntypedMessage> {
        self.request.to_untyped_message()
    }

    fn parse_message(
        method: &str,
        params: &serde_json::Value,
    ) -> agent_client_protocol::Result<Self> {
        let field_order = params
            .pointer("/requestedSchema/properties")
            .and_then(|properties| properties.as_object())
            .map(|properties| properties.keys().cloned().collect())
            .unwrap_or_default();
        Ok(Self {
            request: CreateElicitationRequest::parse_message(method, params)?,
            field_order,
        })
    }
}

impl JsonRpcRequest for ElicitationRequest {
    type Response = CreateElicitationResponse;
}

/// A pending or resolved elicitation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Elicitation {
    pub nonce: Nonce,
    /// Human-readable prompt.
    pub message: String,
    /// Optional schema-level title (MCP elicitations may set one;
    /// AskUserQuestion does not).
    pub title: Option<String>,
    /// Optional schema-level description, rendered under the message.
    pub description: Option<String>,
    /// Tool call this elicitation belongs to, when the agent scoped it to
    /// one.
    pub tool_call_id: Option<String>,
    #[serde(
        flatten,
        serialize_with = "kind_with_questions",
        deserialize_with = "kind_or_form"
    )]
    pub kind: ElicitationKind,
    pub requested_at: Timestamp,
    pub resolved: Option<ResolvedElicitation>,
}

/// What the user is asked to do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ElicitationKind {
    Form {
        questions: Vec<ElicitationQuestion>,
    },
    /// Open `url` out of band; the answer carries no data.
    Url {
        url: String,
        elicitation_id: String,
    },
}

/// Readers that predate the `mode` tag require `questions`, so a URL row carries an empty list.
fn kind_with_questions<S: serde::Serializer>(
    kind: &ElicitationKind,
    s: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::Error;
    let mut value = serde_json::to_value(kind).map_err(S::Error::custom)?;
    if let Some(fields) = value.as_object_mut() {
        fields
            .entry("questions")
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    }
    value.serialize(s)
}

/// Older peers omit `mode`; read those as forms.
fn kind_or_form<'de, D: serde::Deserializer<'de>>(d: D) -> Result<ElicitationKind, D::Error> {
    use serde::de::Error;
    let mut fields = serde_json::Map::deserialize(d)?;
    fields
        .entry("mode")
        .or_insert_with(|| serde_json::Value::String("form".into()));
    ElicitationKind::deserialize(serde_json::Value::Object(fields)).map_err(D::Error::custom)
}

/// One field of the elicitation form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationQuestion {
    /// Schema property key (`question_0`, `question_0_custom`, ...).
    pub field_key: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub required: bool,
    pub kind: ElicitationFieldKind,
    /// Selectable options for `SingleSelect` / `MultiSelect`; empty for
    /// every other kind.
    pub options: Vec<ElicitationOption>,
    /// Multi-select bounds.
    pub min_items: Option<u64>,
    pub max_items: Option<u64>,
    /// String bounds (`FreeText`).
    pub min_length: Option<u32>,
    pub max_length: Option<u32>,
    /// Regular expression the string must match (`FreeText`).
    pub pattern: Option<String>,
    /// String format annotation (`email`, `uri`, `date`, `date-time`, or
    /// a passthrough custom token); a UI hint only, never a hard gate.
    pub format: Option<String>,
    /// Numeric bounds (`Number` / `Integer`), kept as `f64` so a single
    /// pair covers both; integer fields still validate integrality.
    pub minimum: Option<f64>,
    pub maximum: Option<f64>,
    /// Pre-fill value, shaped to match the field's answer kind.
    pub default: Option<AnswerValue>,
    /// Field key of the question this free-text box is the "Other" answer of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_for: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElicitationFieldKind {
    /// Plain string input (the AskUserQuestion "custom answer" box, or any
    /// unconstrained MCP string field).
    FreeText,
    /// Pick exactly one option (rendered as radios).
    SingleSelect,
    /// Pick zero or more options (rendered as checkboxes).
    MultiSelect,
    /// Floating-point number input.
    Number,
    /// Integer number input.
    Integer,
    /// Boolean input (rendered as a checkbox / toggle).
    Boolean,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElicitationOption {
    /// Value echoed back to the agent.
    pub value: String,
    /// Human-readable label.
    pub label: String,
    /// Optional per-option description (e.g. AskUserQuestion's pros/cons
    /// text).
    pub description: Option<String>,
    /// Option body the adapter forwards under `_meta`, e.g. a drafted reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedElicitation {
    pub outcome: ElicitationOutcome,
    pub resolved_at: Timestamp,
}

/// One answered question, rendered for the transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationAnswer {
    pub question: String,
    pub answer: String,
}

/// Separator the claude-agent-acp adapter wedges between an AskUserQuestion
/// option's label and its description when flattening into the enum title
/// (`"<label> <sep> <description>"`).
const OPTION_DESC_SEP: &str = " \u{2014} ";

/// `_meta` key under which the adapter carries an option's `preview`.
const OPTION_META_KEY: &str = "_claude/askUserQuestionOption";

/// The non-blank text typed in `question`'s "Other" box.
fn other_text<'a>(
    question: &ElicitationQuestion,
    questions: &[ElicitationQuestion],
    answers: &'a BTreeMap<String, AnswerValue>,
) -> Option<&'a str> {
    let other = questions
        .iter()
        .find(|q| q.other_for.as_ref() == Some(&question.field_key))?;
    match answers.get(&other.field_key)? {
        AnswerValue::Text(text) => Some(text.trim()).filter(|text| !text.is_empty()),
        _ => None,
    }
}

/// Render the user's submitted answers into display-ready pairs, in the
/// form's question order. An "Other" text joins its question's answer.
pub fn summarize_answers(
    elicitation: &Elicitation,
    answers: &BTreeMap<String, AnswerValue>,
) -> Vec<ElicitationAnswer> {
    let mut out = Vec::new();
    let ElicitationKind::Form { questions } = &elicitation.kind else {
        return out;
    };
    for question in questions.iter().filter(|q| q.other_for.is_none()) {
        // Map a selected option value to its human label.
        let label_for = |raw: &str| -> String {
            match question.options.iter().find(|o| o.value == raw) {
                Some(o) if !o.label.starts_with(&format!("{raw}{OPTION_DESC_SEP}")) => {
                    o.label.clone()
                }
                _ => raw.to_string(),
            }
        };
        let picked = answers.get(&question.field_key).map(|value| match value {
            AnswerValue::Bool(b) => {
                if *b {
                    "Yes".to_string()
                } else {
                    "No".to_string()
                }
            }
            AnswerValue::Integer(i) => i.to_string(),
            AnswerValue::Number(n) => n.to_string(),
            AnswerValue::Text(s) => label_for(s),
            AnswerValue::List(values) => values
                .iter()
                .map(|v| label_for(v))
                .collect::<Vec<_>>()
                .join(", "),
        });
        let other = other_text(question, questions, answers);
        let answer = match (picked, other) {
            (Some(picked), Some(other)) if !picked.is_empty() => {
                format!("{picked}; Other: {other}")
            }
            (_, Some(other)) => other.to_string(),
            (Some(picked), None) => picked,
            (None, None) => continue,
        };
        let question = question
            .title
            .clone()
            .unwrap_or_else(|| question.field_key.clone());
        out.push(ElicitationAnswer { question, answer });
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ElicitationOutcome {
    /// User submitted answers (ACP `accept`).
    Accepted,
    /// User skipped (ACP `decline`): the agent continues with no answer.
    Declined,
    /// Cancelled (ACP `cancel`), or torn down without a user decision
    /// (daemon restart, agent cancel).
    Cancelled,
}

/// Reason a form schema could not be normalized for the structured view.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ElicitationParseError {
    /// A mode this client does not implement.
    #[error("elicitation mode is not supported")]
    UnsupportedMode,
    /// URL-mode target that is not a well-formed http(s) URL. The URL is
    /// left out of the message because it may carry secrets.
    #[error("elicitation url is not a valid http(s) url")]
    InvalidUrl,
    /// A field used a JSON-Schema kind the structured view cannot render.
    #[error("elicitation field {0:?} uses an unsupported schema kind")]
    UnsupportedField(String),
}

/// Why a submitted answer set was rejected before reaching the agent.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ElicitationValidationError {
    #[error("answer for unknown field {0:?}")]
    UnknownField(String),
    #[error("field {0:?} expected a {1} value")]
    WrongValueType(String, &'static str),
    #[error("field {field:?} got option {value:?} which is not offered")]
    InvalidOption { field: String, value: String },
    #[error("required field {0:?} was not answered")]
    MissingRequired(String),
    #[error("field {field:?} needs at least {min} selection(s)")]
    TooFewItems { field: String, min: u64 },
    #[error("field {field:?} allows at most {max} selection(s)")]
    TooManyItems { field: String, max: u64 },
    #[error("field {field:?} must be at least {min} character(s)")]
    TooShort { field: String, min: u32 },
    #[error("field {field:?} must be at most {max} character(s)")]
    TooLong { field: String, max: u32 },
    #[error("field {field:?} does not match the required pattern")]
    PatternMismatch { field: String },
    #[error("field {field:?} is out of the allowed range")]
    OutOfRange { field: String },
    #[error("field {field:?} must be a whole number")]
    NotAnInteger { field: String },
    #[error("a url elicitation is resolved with open")]
    UrlNeedsOpen,
    #[error("open only resolves a url elicitation")]
    OpenOnForm,
}

/// The user's decision, as sent by the web client on resolution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ElicitationResolution {
    /// User submitted the form.
    Accept {
        #[serde(default)]
        answers: BTreeMap<String, AnswerValue>,
    },
    /// User opened the link of a URL elicitation (ACP `accept`).
    Open,
    /// User skipped the form (ACP `decline`).
    Decline,
    /// User aborted the agent's tool call (ACP `cancel`).
    Cancel,
}

/// A submitted (or default) answer value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnswerValue {
    Bool(bool),
    Integer(i64),
    Number(f64),
    Text(String),
    List(Vec<String>),
}

impl ElicitationResolution {
    pub fn outcome(&self) -> ElicitationOutcome {
        match self {
            ElicitationResolution::Accept { .. } | ElicitationResolution::Open => {
                ElicitationOutcome::Accepted
            }
            ElicitationResolution::Decline => ElicitationOutcome::Declined,
            ElicitationResolution::Cancel => ElicitationOutcome::Cancelled,
        }
    }
}

/// A form's properties in the agent's order. Fields `order` misses come last.
fn ordered_fields<'a>(
    properties: &'a BTreeMap<String, ElicitationPropertySchema>,
    order: &'a [String],
) -> impl Iterator<Item = (&'a String, &'a ElicitationPropertySchema)> {
    order
        .iter()
        .filter_map(|key| properties.get_key_value(key))
        .chain(properties.iter().filter(|(key, _)| !order.contains(key)))
}

/// Suffixes agents add to a question's field key to name its "Other" box. ACP
/// has no marker for one.
const OTHER_SUFFIXES: [&str; 2] = ["_custom", "__other"];

/// The field key `question` would be the "Other" box of. A required or
/// prefilled field is a question of its own.
fn other_base(question: &ElicitationQuestion) -> Option<&str> {
    let prefilled =
        matches!(&question.default, Some(AnswerValue::Text(text)) if !text.trim().is_empty());
    if question.kind != ElicitationFieldKind::FreeText || question.required || prefilled {
        return None;
    }
    OTHER_SUFFIXES
        .iter()
        .find_map(|suffix| question.field_key.strip_suffix(suffix))
}

/// Mark each "Other" box with its question and move it right after it.
fn pair_other_boxes(questions: Vec<ElicitationQuestion>) -> Vec<ElicitationQuestion> {
    use ElicitationFieldKind as Kind;
    let choices: BTreeSet<String> = questions
        .iter()
        .filter(|q| {
            matches!(
                q.kind,
                Kind::SingleSelect | Kind::MultiSelect | Kind::Boolean
            )
        })
        .map(|q| q.field_key.clone())
        .collect();
    let mut boxes = BTreeMap::new();
    let mut rest = Vec::with_capacity(questions.len());
    for mut question in questions {
        let base = other_base(&question)
            .filter(|base| choices.contains(*base) && !boxes.contains_key(*base))
            .map(str::to_owned);
        match base {
            Some(base) => {
                question.other_for = Some(base.clone());
                boxes.insert(base, question);
            }
            None => rest.push(question),
        }
    }
    rest.into_iter()
        .flat_map(|question| {
            let other = boxes.remove(&question.field_key);
            std::iter::once(question).chain(other)
        })
        .collect()
}

/// Render a `StringFormat` as the wire token (`email`, `uri`, `date`,
/// `date-time`) so the web can map it to an input type.
fn format_token(format: &StringFormat) -> String {
    match format {
        StringFormat::Email => "email".to_string(),
        StringFormat::Uri => "uri".to_string(),
        StringFormat::Date => "date".to_string(),
        StringFormat::DateTime => "date-time".to_string(),
        // `StringFormat` is non_exhaustive; a future token surfaces as a
        // generic annotation rather than failing the parse.
        _ => "unknown".to_string(),
    }
}

fn empty_question(
    field_key: &str,
    kind: ElicitationFieldKind,
    required: bool,
) -> ElicitationQuestion {
    ElicitationQuestion {
        field_key: field_key.to_string(),
        title: None,
        description: None,
        required,
        kind,
        options: Vec::new(),
        min_items: None,
        max_items: None,
        min_length: None,
        max_length: None,
        pattern: None,
        format: None,
        minimum: None,
        maximum: None,
        default: None,
        other_for: None,
    }
}

fn titled_options(options: &[EnumOption]) -> Vec<ElicitationOption> {
    options
        .iter()
        .map(|o| ElicitationOption {
            value: o.value.clone(),
            label: o.title.clone(),
            description: o.description.clone(),
            preview: aoe_meta::preview_for(&aoe_meta::option_previews([&o.meta]), &o.value)
                .or_else(|| {
                    o.meta
                        .as_ref()
                        .and_then(|m| m.get(OPTION_META_KEY))
                        .and_then(|d| d.get("preview"))
                        .and_then(|p| p.as_str())
                        .map(str::to_owned)
                }),
        })
        .collect()
}

fn bare_options(values: &[String]) -> Vec<ElicitationOption> {
    values
        .iter()
        .map(|v| ElicitationOption {
            value: v.clone(),
            label: v.clone(),
            description: None,
            preview: None,
        })
        .collect()
}

fn parse_field(
    field_key: &str,
    prop: &ElicitationPropertySchema,
    required: bool,
) -> Result<ElicitationQuestion, ElicitationParseError> {
    use ElicitationFieldKind as Kind;
    let question = match prop {
        ElicitationPropertySchema::String(s) => {
            // `oneOf` carries titled options, `enum` bare values, neither free text.
            let (kind, options) = match (&s.one_of, &s.enum_values) {
                (Some(one_of), _) => (Kind::SingleSelect, titled_options(one_of)),
                (None, Some(values)) => (Kind::SingleSelect, bare_options(values)),
                (None, None) => (Kind::FreeText, Vec::new()),
            };
            ElicitationQuestion {
                title: s.title.clone(),
                description: s.description.clone(),
                options,
                min_length: s.min_length,
                max_length: s.max_length,
                pattern: s.pattern.clone(),
                format: s.format.as_ref().map(format_token),
                default: s.default.clone().map(AnswerValue::Text),
                ..empty_question(field_key, kind, required)
            }
        }
        ElicitationPropertySchema::Array(a) => ElicitationQuestion {
            title: a.title.clone(),
            description: a.description.clone(),
            options: match &a.items {
                MultiSelectItems::Titled(t) => titled_options(&t.options),
                MultiSelectItems::String(u) => bare_options(&u.values),
                _ => Vec::new(),
            },
            min_items: a.min_items,
            max_items: a.max_items,
            default: a.default.clone().map(AnswerValue::List),
            ..empty_question(field_key, Kind::MultiSelect, required)
        },
        ElicitationPropertySchema::Number(n) => ElicitationQuestion {
            title: n.title.clone(),
            description: n.description.clone(),
            minimum: n.minimum,
            maximum: n.maximum,
            default: n.default.map(AnswerValue::Number),
            ..empty_question(field_key, Kind::Number, required)
        },
        ElicitationPropertySchema::Integer(i) => ElicitationQuestion {
            title: i.title.clone(),
            description: i.description.clone(),
            minimum: i.minimum.map(|v| v as f64),
            maximum: i.maximum.map(|v| v as f64),
            default: i.default.map(AnswerValue::Integer),
            ..empty_question(field_key, Kind::Integer, required)
        },
        ElicitationPropertySchema::Boolean(b) => ElicitationQuestion {
            title: b.title.clone(),
            description: b.description.clone(),
            default: b.default.map(AnswerValue::Bool),
            ..empty_question(field_key, Kind::Boolean, required)
        },
        // The schema enum is non_exhaustive.
        _ => {
            return Err(ElicitationParseError::UnsupportedField(
                field_key.to_string(),
            ))
        }
    };
    Ok(question)
}

/// Normalize an `elicitation/create` request (form or URL mode) into the view
/// model the structured view renders.
pub fn parse_elicitation(
    nonce: Nonce,
    ElicitationRequest {
        request,
        field_order,
    }: &ElicitationRequest,
    requested_at: Timestamp,
) -> Result<Elicitation, ElicitationParseError> {
    let scope = match &request.mode {
        ElicitationMode::Form(form) => &form.scope,
        ElicitationMode::Url(url) => &url.scope,
        _ => return Err(ElicitationParseError::UnsupportedMode),
    };
    let tool_call_id = match scope {
        ElicitationScope::Session(scope) => scope.tool_call_id.as_ref().map(|id| id.0.to_string()),
        // Request-scoped (pre-session) elicitations, plus any future
        // scope variant: no tool call to anchor the card to.
        _ => None,
    };
    let (kind, title, description) = match &request.mode {
        ElicitationMode::Form(form) => {
            let schema: &ElicitationSchema = &form.requested_schema;
            let required = schema.required.clone().unwrap_or_default();
            let mut questions = Vec::with_capacity(schema.properties.len());
            for (field_key, prop) in ordered_fields(&schema.properties, field_order) {
                questions.push(parse_field(field_key, prop, required.contains(field_key))?);
            }
            let mut questions = pair_other_boxes(questions);
            // A request-level preview names a value, so it applies only when one option in
            // the form has it, and never over that option's own preview.
            for preview in aoe_meta::option_previews([&request.meta]) {
                let mut matching = questions
                    .iter_mut()
                    .flat_map(|q| q.options.iter_mut())
                    .filter(|o| o.value == preview.option_id);
                if let (Some(option), None) = (matching.next(), matching.next()) {
                    option.preview.get_or_insert(preview.markdown);
                }
            }
            (
                ElicitationKind::Form { questions },
                schema.title.clone(),
                schema.description.clone(),
            )
        }
        ElicitationMode::Url(url) => {
            let parsed = parse_http_url(&url.url).ok_or(ElicitationParseError::InvalidUrl)?;
            // Normalized once so every client shows and opens the same string.
            let kind = ElicitationKind::Url {
                url: parsed.as_str().to_string(),
                elicitation_id: url.elicitation_id.0.to_string(),
            };
            (kind, None, None)
        }
        _ => return Err(ElicitationParseError::UnsupportedMode),
    };
    Ok(Elicitation {
        nonce,
        message: request.message.clone(),
        title,
        description,
        tool_call_id,
        kind,
        requested_at,
        resolved: None,
    })
}

/// Parses `raw`, accepting only http(s).
fn parse_http_url(raw: &str) -> Option<reqwest::Url> {
    reqwest::Url::parse(raw)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
}

/// Only http(s) may be opened or shown as a link.
pub fn is_http_url(raw: &str) -> bool {
    parse_http_url(raw).is_some()
}

/// The string to store for a free-text or single-select answer; `None`
/// when an optional field was left blank.
fn validate_text(
    question: &ElicitationQuestion,
    answer: &AnswerValue,
) -> Result<Option<String>, ElicitationValidationError> {
    let field = || question.field_key.clone();
    let text = match answer {
        AnswerValue::Text(text) => text.clone(),
        // Scalars coerce so free text stays forgiving; selects are checked below.
        AnswerValue::Integer(i) => i.to_string(),
        AnswerValue::Number(n) => n.to_string(),
        AnswerValue::Bool(b) => b.to_string(),
        AnswerValue::List(_) => {
            return Err(ElicitationValidationError::WrongValueType(
                field(),
                "string",
            ))
        }
    };
    if question.kind == ElicitationFieldKind::SingleSelect
        && !text.is_empty()
        && !question.options.iter().any(|o| o.value == text)
    {
        return Err(ElicitationValidationError::InvalidOption {
            field: field(),
            value: text,
        });
    }
    if text.is_empty() {
        return missing(question);
    }
    // Length and pattern bound typed text only, never a fixed option.
    if question.kind == ElicitationFieldKind::FreeText {
        let len = text.chars().count() as u32;
        if let Some(min) = question.min_length.filter(|&min| len < min) {
            return Err(ElicitationValidationError::TooShort {
                field: field(),
                min,
            });
        }
        if let Some(max) = question.max_length.filter(|&max| len > max) {
            return Err(ElicitationValidationError::TooLong {
                field: field(),
                max,
            });
        }
        // An invalid pattern from the agent is no constraint rather than a wall.
        let mismatch = question
            .pattern
            .as_deref()
            .and_then(|p| regex::Regex::new(p).ok())
            .is_some_and(|re| !re.is_match(&text));
        if mismatch {
            return Err(ElicitationValidationError::PatternMismatch { field: field() });
        }
    }
    Ok(Some(text))
}

fn missing<T>(question: &ElicitationQuestion) -> Result<Option<T>, ElicitationValidationError> {
    if question.required {
        return Err(ElicitationValidationError::MissingRequired(
            question.field_key.clone(),
        ));
    }
    Ok(None)
}

fn check_range(
    question: &ElicitationQuestion,
    value: f64,
) -> Result<(), ElicitationValidationError> {
    if question.minimum.is_some_and(|min| value < min)
        || question.maximum.is_some_and(|max| value > max)
    {
        return Err(ElicitationValidationError::OutOfRange {
            field: question.field_key.clone(),
        });
    }
    Ok(())
}

/// Validate one answer against its question; `None` for an unanswered optional field.
fn field_content(
    question: &ElicitationQuestion,
    answer: Option<&AnswerValue>,
) -> Result<Option<ElicitationContentValue>, ElicitationValidationError> {
    use ElicitationValidationError as E;
    let field = || question.field_key.clone();
    let Some(answer) = answer else {
        return missing(question);
    };
    let wrong = |ty| Err(E::WrongValueType(field(), ty));
    let value = match question.kind {
        ElicitationFieldKind::MultiSelect => {
            let AnswerValue::List(selected) = answer else {
                return wrong("list");
            };
            if let Some(value) = selected
                .iter()
                .find(|v| !question.options.iter().any(|o| &o.value == *v))
            {
                return Err(E::InvalidOption {
                    field: field(),
                    value: value.clone(),
                });
            }
            if selected.is_empty() {
                return missing(question);
            }
            let n = selected.len() as u64;
            if let Some(min) = question.min_items.filter(|&min| n < min) {
                return Err(E::TooFewItems {
                    field: field(),
                    min,
                });
            }
            if let Some(max) = question.max_items.filter(|&max| n > max) {
                return Err(E::TooManyItems {
                    field: field(),
                    max,
                });
            }
            ElicitationContentValue::StringArray(selected.clone())
        }
        ElicitationFieldKind::SingleSelect | ElicitationFieldKind::FreeText => {
            match validate_text(question, answer)? {
                Some(text) => ElicitationContentValue::String(text),
                None => return Ok(None),
            }
        }
        ElicitationFieldKind::Number => {
            let value = match answer {
                AnswerValue::Number(n) => *n,
                AnswerValue::Integer(i) => *i as f64,
                _ => return wrong("number"),
            };
            check_range(question, value)?;
            ElicitationContentValue::Number(value)
        }
        ElicitationFieldKind::Integer => {
            let value = match answer {
                AnswerValue::Integer(i) => *i,
                // The browser may send a whole number as a JSON float.
                AnswerValue::Number(n)
                    if n.is_finite()
                        && n.fract() == 0.0
                        && *n >= i64::MIN as f64
                        && *n <= i64::MAX as f64 =>
                {
                    *n as i64
                }
                AnswerValue::Number(n) if n.is_finite() && n.fract() != 0.0 => {
                    return Err(E::NotAnInteger { field: field() });
                }
                AnswerValue::Number(_) => return Err(E::OutOfRange { field: field() }),
                _ => return wrong("integer"),
            };
            check_range(question, value as f64)?;
            ElicitationContentValue::Integer(value)
        }
        ElicitationFieldKind::Boolean => {
            let AnswerValue::Bool(value) = answer else {
                return wrong("boolean");
            };
            ElicitationContentValue::Boolean(*value)
        }
    };
    Ok(Some(value))
}

/// Validate a user resolution against the normalized form and build the ACP
/// response; the browser is never trusted to send well-formed answers.
pub fn build_response(
    elicitation: &Elicitation,
    resolution: ElicitationResolution,
) -> Result<CreateElicitationResponse, ElicitationValidationError> {
    let answers = match resolution {
        ElicitationResolution::Decline => {
            return Ok(CreateElicitationResponse::new(ElicitationAction::Decline));
        }
        ElicitationResolution::Cancel => {
            return Ok(CreateElicitationResponse::new(ElicitationAction::Cancel));
        }
        ElicitationResolution::Open => {
            return match elicitation.kind {
                ElicitationKind::Url { .. } => Ok(CreateElicitationResponse::new(
                    ElicitationAction::Accept(ElicitationAcceptAction::new()),
                )),
                ElicitationKind::Form { .. } => Err(ElicitationValidationError::OpenOnForm),
            };
        }
        ElicitationResolution::Accept { answers } => answers,
    };
    let ElicitationKind::Form { questions } = &elicitation.kind else {
        return Err(ElicitationValidationError::UrlNeedsOpen);
    };
    if let Some(key) = answers
        .keys()
        .find(|key| !questions.iter().any(|q| &q.field_key == *key))
    {
        return Err(ElicitationValidationError::UnknownField(key.clone()));
    }
    let mut content = BTreeMap::new();
    for question in questions {
        let answer = answers.get(&question.field_key);
        let blank = match answer {
            None => true,
            Some(AnswerValue::Text(text)) => text.is_empty(),
            Some(AnswerValue::List(values)) => values.is_empty(),
            Some(_) => false,
        };
        // Only a `__other` text stands in for a pick: agents with a `_custom` box
        // still check `required` against their schema.
        if blank
            && questions.iter().any(|q| {
                q.other_for.as_ref() == Some(&question.field_key)
                    && q.field_key.ends_with("__other")
            })
            && other_text(question, questions, &answers).is_some()
        {
            continue;
        }
        if let Some(value) = field_content(question, answer)? {
            content.insert(question.field_key.clone(), value);
        }
    }
    Ok(CreateElicitationResponse::new(ElicitationAction::Accept(
        ElicitationAcceptAction::new().content(content),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        BooleanPropertySchema, ElicitationFormMode, ElicitationSessionScope, ElicitationUrlMode,
        IntegerPropertySchema, MultiSelectPropertySchema, NumberPropertySchema,
        StringPropertySchema,
    };
    use ElicitationFieldKind as Kind;
    use ElicitationValidationError as E;

    fn unordered(request: CreateElicitationRequest) -> ElicitationRequest {
        ElicitationRequest {
            request,
            field_order: Vec::new(),
        }
    }

    fn parse(schema: ElicitationSchema) -> Elicitation {
        let request = CreateElicitationRequest::new(
            ElicitationFormMode::new(ElicitationSessionScope::new("sess-1"), schema),
            "Pick one?",
        );
        parse_elicitation(Nonce::new(), &unordered(request), Timestamp::now()).unwrap()
    }

    fn preview_meta(preview: &str) -> agent_client_protocol::v1::schema::Meta {
        let mut meta = agent_client_protocol::v1::schema::Meta::new();
        meta.insert(
            OPTION_META_KEY.into(),
            serde_json::json!({ "preview": preview }),
        );
        meta
    }

    fn option(value: &str, label: &str) -> ElicitationOption {
        ElicitationOption {
            value: value.into(),
            label: label.into(),
            description: None,
            preview: None,
        }
    }

    fn form(questions: Vec<ElicitationQuestion>) -> Elicitation {
        Elicitation {
            nonce: Nonce::new(),
            message: "q".into(),
            title: None,
            description: None,
            tool_call_id: None,
            kind: ElicitationKind::Form { questions },
            requested_at: Timestamp::now(),
            resolved: None,
        }
    }

    fn questions(e: &Elicitation) -> &[ElicitationQuestion] {
        match &e.kind {
            ElicitationKind::Form { questions } => questions,
            other => panic!("expected form, got {other:?}"),
        }
    }

    fn questions_mut(e: &mut Elicitation) -> &mut Vec<ElicitationQuestion> {
        match &mut e.kind {
            ElicitationKind::Form { questions } => questions,
            other => panic!("expected form, got {other:?}"),
        }
    }

    /// A required yes/no select plus an optional multi-select of at most one tag.
    fn sample_form() -> Elicitation {
        form(vec![
            ElicitationQuestion {
                options: vec![option("Yes", "Yes"), option("No", "No")],
                ..empty_question("question_0", Kind::SingleSelect, true)
            },
            ElicitationQuestion {
                max_items: Some(1),
                options: vec![option("a", "A"), option("b", "B")],
                ..empty_question("tags", Kind::MultiSelect, false)
            },
        ])
    }

    fn answers(pairs: Vec<(&str, AnswerValue)>) -> BTreeMap<String, AnswerValue> {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    fn respond(
        e: &Elicitation,
        pairs: Vec<(&str, AnswerValue)>,
    ) -> Result<BTreeMap<String, ElicitationContentValue>, ElicitationValidationError> {
        let resolution = ElicitationResolution::Accept {
            answers: answers(pairs),
        };
        match build_response(e, resolution)?.action {
            ElicitationAction::Accept(a) => Ok(a.content.unwrap_or_default()),
            other => panic!("expected accept, got {other:?}"),
        }
    }

    fn text(s: &str) -> AnswerValue {
        AnswerValue::Text(s.into())
    }

    #[test]
    fn parses_questions_in_order_with_constraints_and_defaults() {
        let e = parse(
            ElicitationSchema::new()
                .title("Profile")
                .description("Tell us about yourself")
                .property(
                    "question_0",
                    StringPropertySchema::new().title("Pick one").one_of(vec![
                        EnumOption::new("Yes", "Yes")
                            .description("Ships now")
                            .meta(preview_meta("draft A")),
                        EnumOption::new("No", "No"),
                    ]),
                    true,
                )
                .property(
                    "question_1",
                    MultiSelectPropertySchema::titled(vec![
                        EnumOption::new("a", "Apple")
                            .description("Crisp")
                            .meta(preview_meta("draft B")),
                        EnumOption::new("b", "Banana"),
                    ]),
                    false,
                )
                .property(
                    "question_2",
                    StringPropertySchema::new().enum_values(vec!["Yes".into(), "No".into()]),
                    false,
                )
                .property(
                    "question_3",
                    MultiSelectPropertySchema::new(vec!["a".into(), "b".into()]),
                    false,
                ),
        );
        assert_eq!(e.message, "Pick one?");
        assert_eq!(e.title.as_deref(), Some("Profile"));
        assert_eq!(e.description.as_deref(), Some("Tell us about yourself"));
        let kinds: Vec<_> = questions(&e).iter().map(|q| (q.kind, q.required)).collect();
        assert_eq!(
            kinds,
            [
                (Kind::SingleSelect, true),
                (Kind::MultiSelect, false),
                (Kind::SingleSelect, false),
                (Kind::MultiSelect, false)
            ]
        );
        let descriptions = |i: usize| -> Vec<Option<&str>> {
            questions(&e)[i]
                .options
                .iter()
                .map(|o| o.description.as_deref())
                .collect()
        };
        let previews = |i: usize| -> Vec<Option<&str>> {
            questions(&e)[i]
                .options
                .iter()
                .map(|o| o.preview.as_deref())
                .collect()
        };
        assert_eq!(previews(0), [Some("draft A"), None]);
        assert_eq!(previews(1), [Some("draft B"), None]);
        assert_eq!(previews(2), [None, None]);
        assert_eq!(descriptions(0), [Some("Ships now"), None]);
        assert_eq!(descriptions(1), [Some("Crisp"), None]);
        assert_eq!(
            descriptions(2),
            [None, None],
            "bare enums carry no description"
        );
        assert_eq!(descriptions(3), [None, None]);
        assert_eq!(questions(&e)[1].options[0].label, "Apple");
        assert_eq!(questions(&e)[2].options[0].label, "Yes");

        // A request-level preview lands only on a value unique in the form, never over its own.
        let schema = ElicitationSchema::new()
            .property(
                "question_0",
                StringPropertySchema::new().one_of(vec![
                    EnumOption::new("yes", "Yes"),
                    EnumOption::new("ship", "Ship").meta(preview_meta("own")),
                ]),
                true,
            )
            .property(
                "question_1",
                StringPropertySchema::new().enum_values(vec!["yes".into(), "hold".into()]),
                true,
            );
        for (option_id, want) in [
            ("yes", [[None, Some("own")], [None, None]]),
            ("hold", [[None, Some("own")], [None, Some("request")]]),
            ("ship", [[None, Some("own")], [None, None]]),
        ] {
            let mut request = CreateElicitationRequest::new(
                ElicitationFormMode::new(ElicitationSessionScope::new("sess-1"), schema.clone()),
                "Pick one?",
            );
            request.meta = serde_json::json!({"aoe": {"v": 4, "key": "k",
                "option_preview": {"option_id": option_id, "markdown": "request"}}})
            .as_object()
            .cloned();
            let e = parse_elicitation(Nonce::new(), &unordered(request), Timestamp::now()).unwrap();
            let got: Vec<Vec<Option<&str>>> = questions(&e)
                .iter()
                .map(|q| q.options.iter().map(|o| o.preview.as_deref()).collect())
                .collect();
            assert_eq!(got, want, "{option_id}");
        }

        let e = parse(
            ElicitationSchema::new()
                .property(
                    "question_0",
                    NumberPropertySchema::new()
                        .minimum(0.0)
                        .maximum(1.0)
                        .default_value(0.5),
                    true,
                )
                .property(
                    "question_1",
                    IntegerPropertySchema::new().minimum(1).maximum(10),
                    false,
                )
                .property(
                    "question_2",
                    BooleanPropertySchema::new().default_value(true),
                    false,
                )
                .property(
                    "question_3",
                    StringPropertySchema::email()
                        .min_length(3)
                        .max_length(64)
                        .pattern("^.+@.+$")
                        .default_value("a@b.co"),
                    true,
                ),
        );
        let [number, integer, boolean, email] = questions(&e) else {
            panic!("four questions");
        };
        assert_eq!(
            (number.kind, number.minimum, number.maximum, &number.default),
            (
                Kind::Number,
                Some(0.0),
                Some(1.0),
                &Some(AnswerValue::Number(0.5))
            )
        );
        assert_eq!(
            (integer.kind, integer.minimum, integer.maximum),
            (Kind::Integer, Some(1.0), Some(10.0))
        );
        assert_eq!(
            (boolean.kind, &boolean.default),
            (Kind::Boolean, &Some(AnswerValue::Bool(true)))
        );
        assert_eq!(email.kind, Kind::FreeText);
        assert_eq!((email.min_length, email.max_length), (Some(3), Some(64)));
        assert_eq!(email.pattern.as_deref(), Some("^.+@.+$"));
        assert_eq!(email.format.as_deref(), Some("email"));
        assert_eq!(email.default, Some(text("a@b.co")));
    }

    #[test]
    fn a_form_keeps_its_wire_order_and_an_other_box_answers_its_question() {
        let choice = serde_json::json!({"type": "string", "enum": ["pg", "sqlite"]});
        let free = serde_json::json!({"type": "string"});
        let params = serde_json::json!({
            "mode": "form", "sessionId": "s", "message": "Pick",
            "requestedSchema": {"type": "object", "required": ["z_store", "card_custom"], "properties": {
                "z_store": choice,
                "card": {"type": "boolean"},
                "z_store__other": free,
                "b": choice,
                "b_custom": free,
                // Required or prefilled: a question of its own.
                "card_custom": free,
                "b__other": {"type": "string", "default": "x"},
                "note": free,
                "note_custom": free,
            }},
        });
        let request = ElicitationRequest::parse_message("elicitation/create", &params).unwrap();
        let e = parse_elicitation(Nonce::new(), &request, Timestamp::now()).unwrap();
        let fields: Vec<_> = questions(&e)
            .iter()
            .map(|q| (q.field_key.as_str(), q.other_for.as_deref()))
            .collect();
        assert_eq!(
            fields,
            [
                ("z_store", None),
                ("z_store__other", Some("z_store")),
                ("card", None),
                ("b", None),
                ("b_custom", Some("b")),
                ("card_custom", None),
                ("b__other", None),
                ("note", None),
                ("note_custom", None),
            ]
        );
    }

    /// A required `region` choice and its "Other" box.
    fn region_form(kind: Kind, box_key: &str) -> Elicitation {
        form(vec![
            ElicitationQuestion {
                options: vec![option("eu", "Europe"), option("us", "America")],
                ..empty_question("region", kind, true)
            },
            ElicitationQuestion {
                other_for: Some("region".into()),
                max_length: Some(5),
                ..empty_question(box_key, Kind::FreeText, false)
            },
        ])
    }

    #[test]
    fn only_a_double_underscore_other_box_replaces_a_required_pick() {
        let missing = || E::MissingRequired("region".into());
        for kind in [Kind::SingleSelect, Kind::MultiSelect, Kind::Boolean] {
            for (key, replaces) in [("region_custom", false), ("region__other", true)] {
                let e = region_form(kind, key);
                let got = respond(&e, vec![(key, text("Asia"))])
                    .map(|content| content.into_keys().collect::<Vec<_>>());
                let want = replaces.then(|| vec![key.to_string()]).ok_or_else(missing);
                assert_eq!(got, want, "{kind:?} {key}");
                assert_eq!(respond(&e, vec![(key, text(" "))]), Err(missing()));
            }
        }
        let e = region_form(Kind::SingleSelect, "region__other");
        let both = |pick, typed| vec![("region", text(pick)), ("region__other", text(typed))];
        assert_eq!(respond(&e, both("eu", "Asia")).unwrap().len(), 2);
        assert!(matches!(
            respond(&e, both("mars", "Asia")),
            Err(E::InvalidOption { .. })
        ));
        assert!(matches!(
            respond(&e, both("eu", "Oceania")),
            Err(E::TooLong { .. })
        ));
        let mut e = region_form(Kind::MultiSelect, "region__other");
        questions_mut(&mut e)[0].min_items = Some(2);
        let one = AnswerValue::List(vec!["eu".into()]);
        assert!(matches!(
            respond(&e, vec![("region", one), ("region__other", text("Asia"))]),
            Err(E::TooFewItems { .. })
        ));
    }

    #[test]
    fn a_summary_labels_the_text_typed_beside_a_pick() {
        let list = |v: &[&str]| AnswerValue::List(v.iter().map(|s| s.to_string()).collect());
        for (key, pick, typed, want) in [
            ("region_custom", text("eu"), " Asia ", "Europe; Other: Asia"),
            (
                "region__other",
                list(&["eu", "us"]),
                "Asia",
                "Europe, America; Other: Asia",
            ),
            ("region__other", text(""), "Asia", "Asia"),
            ("region__other", text("eu"), " ", "Europe"),
        ] {
            let e = region_form(Kind::SingleSelect, key);
            let rows = summarize_answers(&e, &answers(vec![("region", pick), (key, text(typed))]));
            assert_eq!(rows[0].answer, want);
            assert_eq!(rows.len(), 1);
        }
    }

    #[test]
    fn build_response_maps_decisions_and_validates_answers() {
        let e = sample_form();
        for (resolution, want) in [
            (ElicitationResolution::Decline, "Decline"),
            (ElicitationResolution::Cancel, "Cancel"),
        ] {
            let action = build_response(&e, resolution).unwrap().action;
            assert!(format!("{action:?}").starts_with(want), "{action:?}");
        }

        let content = respond(
            &e,
            vec![
                ("question_0", text("Yes")),
                ("tags", AnswerValue::List(vec!["a".into()])),
            ],
        )
        .unwrap();
        assert_eq!(
            content,
            BTreeMap::from([
                (
                    "question_0".to_string(),
                    ElicitationContentValue::String("Yes".into())
                ),
                (
                    "tags".to_string(),
                    ElicitationContentValue::StringArray(vec!["a".into()])
                ),
            ])
        );

        let two_tags = AnswerValue::List(vec!["a".into(), "b".into()]);
        let cases = [
            (vec![("nope", text("x"))], E::UnknownField("nope".into())),
            (
                vec![("question_0", text("Maybe"))],
                E::InvalidOption {
                    field: "question_0".into(),
                    value: "Maybe".into(),
                },
            ),
            (
                vec![("tags", AnswerValue::List(vec!["a".into()]))],
                E::MissingRequired("question_0".into()),
            ),
            (
                vec![("question_0", text("Yes")), ("tags", two_tags)],
                E::TooManyItems {
                    field: "tags".into(),
                    max: 1,
                },
            ),
        ];
        for (pairs, want) in cases {
            assert_eq!(respond(&e, pairs), Err(want));
        }

        // An optional multi-select's min_items only bounds a selection actually made.
        let mut e = sample_form();
        questions_mut(&mut e)[1].min_items = Some(2);
        let content = respond(&e, vec![("question_0", text("Yes"))]).unwrap();
        assert!(!content.contains_key("tags"));

        let bounded = |kind| {
            form(vec![ElicitationQuestion {
                minimum: Some(0.0),
                maximum: Some(10.0),
                ..empty_question("question_0", kind, true)
            }])
        };
        let string = form(vec![ElicitationQuestion {
            min_length: Some(2),
            max_length: Some(5),
            pattern: Some("^[a-z]+$".into()),
            ..empty_question("question_0", Kind::FreeText, false)
        }]);
        let boolean = form(vec![empty_question("question_0", Kind::Boolean, true)]);
        let (number, integer) = (bounded(Kind::Number), bounded(Kind::Integer));
        let field = || "question_0".to_string();
        // (form, answer, expected content or error)
        let cases: Vec<(
            &Elicitation,
            AnswerValue,
            Result<ElicitationContentValue, E>,
        )> = vec![
            (
                &number,
                AnswerValue::Number(2.5),
                Ok(ElicitationContentValue::Number(2.5)),
            ),
            (
                &number,
                AnswerValue::Number(99.0),
                Err(E::OutOfRange { field: field() }),
            ),
            (
                &integer,
                AnswerValue::Number(3.0),
                Ok(ElicitationContentValue::Integer(3)),
            ),
            (
                &integer,
                AnswerValue::Number(3.5),
                Err(E::NotAnInteger { field: field() }),
            ),
            // A whole float past i64 range must not saturate into range.
            (
                &integer,
                AnswerValue::Number(1e30),
                Err(E::OutOfRange { field: field() }),
            ),
            (
                &boolean,
                AnswerValue::Bool(true),
                Ok(ElicitationContentValue::Boolean(true)),
            ),
            (
                &boolean,
                text("yes"),
                Err(E::WrongValueType(field(), "boolean")),
            ),
            (
                &string,
                text("a"),
                Err(E::TooShort {
                    field: field(),
                    min: 2,
                }),
            ),
            (
                &string,
                text("toolong"),
                Err(E::TooLong {
                    field: field(),
                    max: 5,
                }),
            ),
            (
                &string,
                text("AB"),
                Err(E::PatternMismatch { field: field() }),
            ),
            (
                &string,
                text("abc"),
                Ok(ElicitationContentValue::String("abc".into())),
            ),
        ];
        for (i, (form, answer, want)) in cases.into_iter().enumerate() {
            let got = respond(form, vec![("question_0", answer)])
                .map(|mut content| content.remove("question_0").expect("answered"));
            assert_eq!(got, want, "case {i}");
        }
    }

    fn url_request(scope: impl Into<ElicitationScope>, url: &str) -> CreateElicitationRequest {
        CreateElicitationRequest::new(ElicitationUrlMode::new(scope, "el-1", url), "Sign in")
    }

    fn parse_url(
        scope: impl Into<ElicitationScope>,
        url: &str,
    ) -> Result<Elicitation, ElicitationParseError> {
        parse_elicitation(
            Nonce::new(),
            &unordered(url_request(scope, url)),
            Timestamp::now(),
        )
    }

    #[test]
    fn url_is_stored_without_embedded_whitespace() {
        let e = parse_url(
            ElicitationSessionScope::new("sess-1"),
            "https://EXA\nMPLE.com/a\tb",
        )
        .unwrap();
        let ElicitationKind::Url { url, .. } = e.kind else {
            panic!("expected url");
        };
        assert_eq!(url, "https://example.com/ab");
    }

    #[test]
    fn rejects_non_http_and_malformed_urls() {
        for url in ["javascript:alert(1)", "file:///etc/passwd", "not a url", ""] {
            assert_eq!(
                parse_url(ElicitationSessionScope::new("sess-1"), url),
                Err(ElicitationParseError::InvalidUrl),
                "{url}"
            );
        }
    }

    #[test]
    fn url_resolves_only_through_open() {
        let e = parse_url(ElicitationSessionScope::new("s"), "https://example.com").unwrap();
        let open = build_response(&e, ElicitationResolution::Open).unwrap();
        let ElicitationAction::Accept(a) = open.action else {
            panic!("expected accept");
        };
        assert_eq!(a.content, None);
        for answers in [answers(vec![]), answers(vec![("x", text("y"))])] {
            assert_eq!(
                build_response(&e, ElicitationResolution::Accept { answers }).unwrap_err(),
                E::UrlNeedsOpen
            );
        }
        assert!(matches!(
            build_response(&e, ElicitationResolution::Decline)
                .unwrap()
                .action,
            ElicitationAction::Decline
        ));
        assert!(matches!(
            build_response(&e, ElicitationResolution::Cancel)
                .unwrap()
                .action,
            ElicitationAction::Cancel
        ));
        assert!(summarize_answers(&e, &answers(vec![("x", text("y"))])).is_empty());
    }

    #[test]
    fn open_is_rejected_on_a_form() {
        assert_eq!(
            build_response(&sample_form(), ElicitationResolution::Open).unwrap_err(),
            E::OpenOnForm
        );
        let wire: ElicitationResolution = serde_json::from_str(r#"{"action":"open"}"#).unwrap();
        assert_eq!(wire, ElicitationResolution::Open);
    }

    #[test]
    fn missing_mode_reads_as_form() {
        let form = sample_form();
        let mut v = serde_json::to_value(&form).unwrap();
        v.as_object_mut().unwrap().remove("mode");
        assert_eq!(serde_json::from_value::<Elicitation>(v).unwrap(), form);
    }
}
