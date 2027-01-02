//! Agent usage and cost reported by ACP adapters and plugins, and the
//! aggregation `aoe stats` and the system-health surfaces read.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

/// Window for the aggregate cost shown next to memory in System Health.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CostWindow {
    #[serde(rename = "24h")]
    Day,
    #[default]
    #[serde(rename = "7d")]
    SevenDays,
    #[serde(rename = "30d")]
    ThirtyDays,
}

impl CostWindow {
    pub const ALL: [Self; 3] = [Self::Day, Self::SevenDays, Self::ThirtyDays];

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "24h" => Some(Self::Day),
            "7d" => Some(Self::SevenDays),
            "30d" => Some(Self::ThirtyDays),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "24h",
            Self::SevenDays => "7d",
            Self::ThirtyDays => "30d",
        }
    }

    pub fn millis(self) -> i64 {
        match self {
            Self::Day => 24 * 60 * 60 * 1000,
            Self::SevenDays => 7 * 24 * 60 * 60 * 1000,
            Self::ThirtyDays => 30 * 24 * 60 * 60 * 1000,
        }
    }
}

/// Token counts reported for a session or turn. `None` means the source did
/// not report that counter; it never stands for zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_write: Option<u64>,
    /// Reasoning or thought tokens when the adapter reports them separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
}

impl TokenCounts {
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cached_read.is_none()
            && self.cached_write.is_none()
            && self.reasoning.is_none()
    }

    /// Replace every reported counter in `self` with `fresh`, keeping the
    /// counters `fresh` omits.
    pub fn merged_with(&self, fresh: &TokenCounts) -> TokenCounts {
        TokenCounts {
            input: fresh.input.or(self.input),
            output: fresh.output.or(self.output),
            cached_read: fresh.cached_read.or(self.cached_read),
            cached_write: fresh.cached_write.or(self.cached_write),
            reasoning: fresh.reasoning.or(self.reasoning),
        }
    }

    /// Add `add` to `self`, counter by counter. A counter absent from either
    /// side contributes nothing.
    pub fn added(&self, add: &TokenCounts) -> TokenCounts {
        let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, None) => a,
            (None, b) => b,
        };
        TokenCounts {
            input: sum(self.input, add.input),
            output: sum(self.output, add.output),
            cached_read: sum(self.cached_read, add.cached_read),
            cached_write: sum(self.cached_write, add.cached_write),
            reasoning: sum(self.reasoning, add.reasoning),
        }
    }
}

/// Token counts attributed to one model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub tokens: TokenCounts,
}

/// An amount in one currency. Currencies are never added together; for example
/// a provider may report "credits" rather than an ISO code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageCost {
    pub amount: f64,
    pub currency: String,
}

/// The latest usage known for one live session, as the measurement snapshot
/// and the system-health views read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentUsage {
    #[serde(default)]
    pub tokens: TokenCounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<UsageCost>,
    /// Per-currency retained totals. `cost` is set only when there is one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub costs: Vec<UsageCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Observation time, epoch milliseconds.
    pub as_of: i64,
    /// `acp` or the plugin id that reported it.
    pub source: String,
}

/// Cumulative totals last seen for a session, used to turn an adapter's
/// cumulative reports into per-turn deltas.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageBaseline {
    #[serde(default)]
    pub tokens: TokenCounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_currency: Option<String>,
}

impl UsageBaseline {
    pub fn from_reported(reported: &ReportedUsage) -> Self {
        Self::default().merged(reported)
    }

    /// Merge a report into this baseline. A counter the report omits keeps its
    /// previous value: absent means "not reported", not zero or reset.
    pub fn merged(&self, reported: &ReportedUsage) -> Self {
        let (cost_amount, cost_currency) = match &reported.cost {
            Some(cost) => (Some(cost.amount), Some(normalize_currency(&cost.currency))),
            None => (self.cost_amount, self.cost_currency.clone()),
        };
        Self {
            tokens: TokenCounts {
                input: reported.tokens.input.or(self.tokens.input),
                output: reported.tokens.output.or(self.tokens.output),
                cached_read: reported.tokens.cached_read.or(self.tokens.cached_read),
                cached_write: reported.tokens.cached_write.or(self.tokens.cached_write),
                reasoning: reported.tokens.reasoning.or(self.tokens.reasoning),
            },
            cost_amount,
            cost_currency,
        }
    }
}

/// One usage report, either cumulative per session (ACP adapters) or for a
/// single turn (plugins).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportedUsage {
    pub tokens: TokenCounts,
    /// Per-model token counts when the source reports a breakdown.
    pub models: Vec<ModelUsage>,
    /// True when the source reports this turn's tokens, not a cumulative
    /// session total that needs the previous baseline subtracted.
    pub tokens_are_turn: bool,
    pub cost: Option<UsageCost>,
    pub model: Option<String>,
    pub source: String,
    pub as_of: i64,
}

/// Per-turn figures after subtracting the previous cumulative baseline.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnDelta {
    pub tokens: TokenCounts,
    /// Cost change since the previous baseline, zero when a reported total did
    /// not change. `None` when the source reported no cost at all.
    pub cost: Option<UsageCost>,
}

impl TurnDelta {
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty() && self.cost.is_none()
    }
}

/// Subtract `previous` from `current`. A counter that fell means the
/// conversation was cleared or reset: it starts a new baseline at its current
/// value rather than reporting a negative delta. A changed cost currency is
/// also a new baseline.
pub fn delta_from_baseline(previous: &UsageBaseline, current: &ReportedUsage) -> TurnDelta {
    let delta = |old: Option<u64>, new: Option<u64>| {
        new.map(|new| match old {
            Some(old) if new >= old => new - old,
            // Reset or first report: the new cumulative starts from zero.
            _ => new,
        })
    };
    let tokens = TokenCounts {
        input: delta(previous.tokens.input, current.tokens.input),
        output: delta(previous.tokens.output, current.tokens.output),
        cached_read: delta(previous.tokens.cached_read, current.tokens.cached_read),
        cached_write: delta(previous.tokens.cached_write, current.tokens.cached_write),
        reasoning: delta(previous.tokens.reasoning, current.tokens.reasoning),
    };
    let cost = current.cost.as_ref().map(|cur| {
        let currency = normalize_currency(&cur.currency);
        let same_currency = previous
            .cost_currency
            .as_deref()
            .is_some_and(|old| normalize_currency(old) == currency);
        let delta = match (previous.cost_amount, same_currency) {
            (Some(old), true) if cur.amount >= old => cur.amount - old,
            _ => cur.amount,
        };
        UsageCost {
            amount: delta,
            currency,
        }
    });
    TurnDelta { tokens, cost }
}

/// Tokens and model parsed from an ACP `usage_update` `_meta` map.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetaUsage {
    pub tokens: Option<TokenCounts>,
    pub model: Option<String>,
    pub models: Vec<ModelUsage>,
}

/// Read token counts and model tolerantly from `_meta`. Recognizes Codex's
/// `_meta.quota.model_usage` (keyed by model or a list of entries) and an
/// `_meta.aoe.usage` object. Unknown keys and shapes are ignored.
pub fn parse_meta_usage(meta: &serde_json::Map<String, serde_json::Value>) -> MetaUsage {
    let quota = meta.get("quota");
    if let Some(models_value) = quota.and_then(|q| q.get("model_usage")) {
        let models = model_usage_from_value(models_value);
        if !models.is_empty() {
            // The quota total already counts every model once; sum the rows only
            // when the top-level count is absent.
            let tokens = quota
                .and_then(|q| q.get("token_count"))
                .and_then(|v| usage_from_object(v, None))
                .and_then(|usage| usage.tokens)
                .or_else(|| sum_model_tokens(&models));
            let model = single_model_name(&models);
            return MetaUsage {
                tokens,
                model,
                models,
            };
        }
    }
    if let Some(usage) = quota
        .and_then(|q| q.get("token_count"))
        .and_then(|v| usage_from_object(v, None))
    {
        return usage;
    }
    if let Some(usage) = meta
        .get("aoe")
        .and_then(|a| a.get("usage"))
        .and_then(|v| usage_from_object(v, None))
    {
        return usage;
    }
    MetaUsage::default()
}

fn model_usage_from_value(value: &serde_json::Value) -> Vec<ModelUsage> {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            entries
                .into_iter()
                .filter_map(|(key, entry)| {
                    let model = string_field(entry, &["model", "model_name", "modelId"])
                        .or_else(|| (!key.is_empty()).then(|| key.clone()));
                    let tokens = usage_from_object(entry, model.clone())
                        .and_then(|usage| usage.tokens)
                        .or_else(|| usage_from_tokens_only(entry))?;
                    Some(ModelUsage { model, tokens })
                })
                .collect()
        }
        serde_json::Value::Array(entries) => entries
            .iter()
            .filter_map(|entry| {
                let usage = usage_from_object(entry, None)?;
                Some(ModelUsage {
                    model: usage.model,
                    tokens: usage.tokens?,
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn sum_model_tokens(models: &[ModelUsage]) -> Option<TokenCounts> {
    let tokens = models.iter().fold(TokenCounts::default(), |total, entry| {
        total.added(&entry.tokens)
    });
    (!tokens.is_empty()).then_some(tokens)
}

fn single_model_name(models: &[ModelUsage]) -> Option<String> {
    let mut names = models
        .iter()
        .filter_map(|entry| entry.model.as_deref().filter(|name| !name.is_empty()));
    let first = names.next()?.to_owned();
    names.all(|name| name == first).then_some(first)
}

fn usage_from_object(value: &serde_json::Value, model: Option<String>) -> Option<MetaUsage> {
    let tokens = usage_from_tokens_only(value.get("token_count").unwrap_or(value))?;
    let model = model.or_else(|| string_field(value, &["model", "model_name", "modelId"]));
    Some(MetaUsage {
        tokens: Some(tokens),
        model,
        models: Vec::new(),
    })
}

fn usage_from_tokens_only(value: &serde_json::Value) -> Option<TokenCounts> {
    let tokens = TokenCounts {
        input: u64_field(value, &["input_tokens", "inputTokens", "input"]),
        output: u64_field(value, &["output_tokens", "outputTokens", "output"]),
        cached_read: u64_field(
            value,
            &[
                "cached_read_tokens",
                "cachedReadTokens",
                "cache_read_input_tokens",
                "cachedInputTokens",
                "cacheReadTokens",
            ],
        ),
        cached_write: u64_field(
            value,
            &[
                "cached_write_tokens",
                "cachedWriteTokens",
                "cache_creation_input_tokens",
                "cacheWriteTokens",
                "cacheWriteInputTokens",
            ],
        ),
        reasoning: u64_field(
            value,
            &[
                "reasoningOutputTokens",
                "reasoning_tokens",
                "reasoningTokens",
                "thoughtTokens",
                "thought_tokens",
            ],
        ),
    };
    (!tokens.is_empty()).then_some(tokens)
}

/// Read ACP's `Usage` value (`IdleStateUpdate.usage`) into token counts.
/// Input/output/thought/cache counters use the schema's camelCase names.
pub fn tokens_from_acp_usage(value: &serde_json::Value) -> Option<TokenCounts> {
    let tokens = TokenCounts {
        input: u64_field(value, &["inputTokens", "input_tokens"]),
        output: u64_field(value, &["outputTokens", "output_tokens"]),
        cached_read: u64_field(
            value,
            &[
                "cachedReadTokens",
                "cached_read_tokens",
                "cachedInputTokens",
            ],
        ),
        cached_write: u64_field(
            value,
            &[
                "cachedWriteTokens",
                "cached_write_tokens",
                "cacheWriteInputTokens",
            ],
        ),
        reasoning: u64_field(
            value,
            &[
                "thoughtTokens",
                "thought_tokens",
                "reasoningOutputTokens",
                "reasoning_tokens",
            ],
        ),
    };
    (!tokens.is_empty()).then_some(tokens)
}

fn u64_field(value: &serde_json::Value, names: &[&str]) -> Option<u64> {
    names
        .iter()
        .find_map(|name| value.get(name).and_then(|v| v.as_u64()))
}

fn string_field(value: &serde_json::Value, names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| value.get(name).and_then(|v| v.as_str()))
        .map(str::to_owned)
}

/// One canonical identity for a currency, so spelling variants share a
/// baseline and aggregate total.
pub fn normalize_currency(currency: &str) -> String {
    currency.trim().to_ascii_uppercase()
}

/// Format an amount with the currency's symbol, or as `<amount> <currency>`
/// when the code has no well-known symbol.
pub fn format_cost(cost: &UsageCost) -> String {
    let symbol = match cost.currency.to_ascii_uppercase().as_str() {
        "USD" => Some("$"),
        "EUR" => Some("€"),
        "GBP" => Some("£"),
        "JPY" => Some("¥"),
        _ => None,
    };
    match symbol {
        Some(symbol) => format!("{symbol}{:.2}", cost.amount),
        None => format!("{:.2} {}", cost.amount, cost.currency),
    }
}

/// Add `amount` to `currency`'s total in `costs`, keeping one entry per currency.
pub fn add_cost(costs: &mut Vec<UsageCost>, cost: &UsageCost) {
    let currency = normalize_currency(&cost.currency);
    if let Some(existing) = costs
        .iter_mut()
        .find(|c| normalize_currency(&c.currency) == currency)
    {
        existing.currency = currency;
        existing.amount += cost.amount;
    } else {
        costs.push(UsageCost {
            amount: cost.amount,
            currency,
        });
    }
}

static CACHE: OnceLock<Mutex<HashMap<String, AgentUsage>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, AgentUsage>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Remember the latest usage for a live session.
pub fn record_cached_usage(session_id: &str, usage: AgentUsage) {
    cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(session_id.to_owned(), usage);
}

pub fn cached_usage(session_id: &str) -> Option<AgentUsage> {
    cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(session_id)
        .cloned()
}

pub fn forget_cached_usage(session_id: &str) {
    cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(session_id);
}

/// What `aoe stats` and `GET /api/system/usage` group rows by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageGroupBy {
    Day,
    Folder,
    Model,
    Agent,
}

impl UsageGroupBy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "day" => Some(Self::Day),
            "folder" => Some(Self::Folder),
            "model" => Some(Self::Model),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Folder => "folder",
            Self::Model => "model",
            Self::Agent => "agent",
        }
    }
}

/// One stored per-turn usage record, as aggregation reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageTurnRecord {
    pub session_id: String,
    pub turn_id: String,
    /// Logical prompt identity shared by per-model slices of one prompt.
    pub turn_key: String,
    pub recorded_at_ms: i64,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub project_path: Option<String>,
    pub tokens: TokenCounts,
    pub cost: Option<UsageCost>,
    /// True when the cost belongs to the whole prompt, not one model slice.
    pub cost_is_prompt_level: bool,
    pub source: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_read_tokens: u64,
    pub cached_write_tokens: u64,
    pub reasoning_tokens: u64,
}

impl UsageTotals {
    fn add(&mut self, tokens: &TokenCounts) {
        self.input_tokens += tokens.input.unwrap_or(0);
        self.output_tokens += tokens.output.unwrap_or(0);
        self.cached_read_tokens += tokens.cached_read.unwrap_or(0);
        self.cached_write_tokens += tokens.cached_write.unwrap_or(0);
        self.reasoning_tokens += tokens.reasoning.unwrap_or(0);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageStatsRow {
    pub key: String,
    pub turns: u64,
    pub tokens: UsageTotals,
    /// One total per currency; never summed across currencies.
    pub costs: Vec<UsageCost>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageStats {
    pub by: UsageGroupBy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    pub rows: Vec<UsageStatsRow>,
    pub costs: Vec<UsageCost>,
}

/// Fold usage turns into rows by the selected dimension. Unknown model, agent
/// and folder keys are grouped under `unknown`.
pub fn aggregate_usage(
    turns: &[UsageTurnRecord],
    by: UsageGroupBy,
    since_ms: Option<i64>,
) -> UsageStats {
    let mut rows: Vec<UsageStatsRow> = Vec::new();
    let mut turns_seen: Vec<HashSet<(String, String)>> = Vec::new();
    let mut totals: Vec<UsageCost> = Vec::new();
    for turn in turns {
        if since_ms.is_some_and(|since| turn.recorded_at_ms < since) {
            continue;
        }
        let key = match by {
            UsageGroupBy::Day => crate::time::Timestamp::from_millis(turn.recorded_at_ms)
                .map(|at| {
                    let text = at.to_rfc3339();
                    text[..10].to_owned()
                })
                .unwrap_or_else(|| "unknown".into()),
            UsageGroupBy::Folder => turn
                .project_path
                .clone()
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            UsageGroupBy::Model => turn
                .model
                .clone()
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            UsageGroupBy::Agent => turn
                .agent
                .clone()
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| "unknown".into()),
        };
        let index = match rows.iter().position(|r| r.key == key) {
            Some(index) => index,
            None => {
                rows.push(UsageStatsRow {
                    key,
                    turns: 0,
                    tokens: UsageTotals::default(),
                    costs: Vec::new(),
                });
                turns_seen.push(HashSet::new());
                rows.len() - 1
            }
        };
        if turns_seen[index].insert((turn.session_id.clone(), turn.turn_key.clone())) {
            rows[index].turns += 1;
        }
        rows[index].tokens.add(&turn.tokens);
        if let Some(cost) = &turn.cost {
            add_cost(&mut totals, cost);
            if !(by == UsageGroupBy::Model && turn.cost_is_prompt_level) {
                add_cost(&mut rows[index].costs, cost);
            }
        }
    }
    rows.sort_by(|a, b| a.key.cmp(&b.key));
    for row in &mut rows {
        row.costs.sort_by(|a, b| {
            a.currency
                .cmp(&b.currency)
                .then(b.amount.total_cmp(&a.amount))
        });
    }
    totals.sort_by(|a, b| a.currency.cmp(&b.currency));
    UsageStats {
        by,
        since_ms,
        rows,
        costs: totals,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_falling_counter_starts_a_new_baseline_not_a_negative_delta() {
        let previous = UsageBaseline {
            tokens: TokenCounts {
                input: Some(100),
                output: Some(50),
                cached_read: Some(10),
                cached_write: None,
                reasoning: None,
            },
            cost_amount: Some(0.50),
            cost_currency: Some("USD".into()),
        };
        let current = ReportedUsage {
            tokens: TokenCounts {
                input: Some(120),
                output: Some(70),
                cached_read: Some(10),
                cached_write: Some(5),
                reasoning: Some(1),
            },
            cost: Some(UsageCost {
                amount: 0.75,
                currency: "USD".into(),
            }),
            model: None,
            models: Vec::new(),
            tokens_are_turn: false,
            source: "acp".into(),
            as_of: 0,
        };
        let delta = delta_from_baseline(&previous, &current);
        assert_eq!(
            delta.tokens,
            TokenCounts {
                input: Some(20),
                output: Some(20),
                cached_read: Some(0),
                cached_write: Some(5),
                reasoning: Some(1),
            }
        );
        assert_eq!(
            delta.cost,
            Some(UsageCost {
                amount: 0.25,
                currency: "USD".into()
            })
        );

        // A cleared conversation reports a smaller cumulative total.
        let reset = ReportedUsage {
            tokens: TokenCounts {
                input: Some(10),
                ..TokenCounts::default()
            },
            cost: Some(UsageCost {
                amount: 0.10,
                currency: "USD".into(),
            }),
            ..current.clone()
        };
        let delta = delta_from_baseline(&previous, &reset);
        assert_eq!(delta.tokens.input, Some(10));
        assert_eq!(delta.cost.map(|c| c.amount), Some(0.10));

        // A changed currency is a new baseline too.
        let other = ReportedUsage {
            cost: Some(UsageCost {
                amount: 3.0,
                currency: "credits".into(),
            }),
            ..current
        };
        assert_eq!(
            delta_from_baseline(&previous, &other).cost,
            Some(UsageCost {
                amount: 3.0,
                currency: "CREDITS".into()
            })
        );
        // Currency spelling does not start a new baseline or a second identity.
        let lower = ReportedUsage {
            cost: Some(UsageCost {
                amount: 0.75,
                currency: "usd".into(),
            }),
            ..other.clone()
        };
        assert_eq!(
            delta_from_baseline(&previous, &lower).cost,
            Some(UsageCost {
                amount: 0.25,
                currency: "USD".into()
            })
        );
    }

    #[test]
    fn an_explicit_zero_cost_is_kept_and_an_unreported_cost_is_none() {
        let current = ReportedUsage {
            tokens: TokenCounts {
                input: Some(10),
                ..TokenCounts::default()
            },
            cost: Some(UsageCost {
                amount: 0.0,
                currency: "USD".into(),
            }),
            ..ReportedUsage::default()
        };
        let delta = delta_from_baseline(&UsageBaseline::default(), &current);
        assert_eq!(
            delta.cost,
            Some(UsageCost {
                amount: 0.0,
                currency: "USD".into()
            })
        );
        let unreported = ReportedUsage {
            cost: None,
            ..current
        };
        assert_eq!(
            delta_from_baseline(&UsageBaseline::default(), &unreported).cost,
            None
        );
    }

    #[test]
    fn a_baseline_keeps_counters_a_later_report_omits() {
        let first = ReportedUsage {
            tokens: TokenCounts {
                input: Some(100),
                output: Some(50),
                cached_read: None,
                cached_write: None,
                reasoning: None,
            },
            cost: Some(UsageCost {
                amount: 0.5,
                currency: "USD".into(),
            }),
            ..ReportedUsage::default()
        };
        let baseline = UsageBaseline::from_reported(&first);
        let omitted = ReportedUsage {
            tokens: TokenCounts {
                input: Some(150),
                ..TokenCounts::default()
            },
            ..ReportedUsage::default()
        };
        let merged = baseline.merged(&omitted);
        assert_eq!(merged.tokens.input, Some(150));
        assert_eq!(merged.tokens.output, Some(50));
        assert_eq!(merged.cost_amount, Some(0.5));
        assert_eq!(merged.cost_currency.as_deref(), Some("USD"));
        assert_eq!(baseline.merged(&ReportedUsage::default()), baseline);
    }

    #[test]
    fn codex_model_usage_and_aoe_usage_meta_are_parsed_tolerantly() {
        let meta = serde_json::json!({
            "quota": {
                "model_usage": {
                    "gpt-5-codex": {
                        "inputTokens": 1200,
                        "outputTokens": 300,
                        "cachedInputTokens": 400
                    }
                }
            }
        });
        let parsed = parse_meta_usage(meta.as_object().unwrap());
        assert_eq!(
            parsed.tokens,
            Some(TokenCounts {
                input: Some(1200),
                output: Some(300),
                cached_read: Some(400),
                cached_write: None,
                reasoning: None,
            })
        );
        assert_eq!(parsed.model.as_deref(), Some("gpt-5-codex"));

        // Unknown keys are ignored rather than failing the parse.
        let meta = serde_json::json!({"quota": {"model_usage": {"x": "nope"}}});
        assert_eq!(
            parse_meta_usage(meta.as_object().unwrap()),
            MetaUsage::default()
        );

        let usage = serde_json::json!({
            "totalTokens": 1500,
            "inputTokens": 1000,
            "outputTokens": 400,
            "cachedReadTokens": 100,
            "cachedWriteTokens": 50
        });
        assert_eq!(
            tokens_from_acp_usage(&usage),
            Some(TokenCounts {
                input: Some(1000),
                output: Some(400),
                cached_read: Some(100),
                cached_write: Some(50),
                reasoning: None,
            })
        );
    }

    #[test]
    fn aggregation_keeps_currencies_separate_and_sorts_by_key() {
        let turn = |at: i64, folder: &str, currency: &str, amount: f64| UsageTurnRecord {
            session_id: "s".into(),
            turn_id: format!("{at}-{folder}-{currency}"),
            turn_key: format!("{at}-{folder}-{currency}"),
            recorded_at_ms: at,
            agent: Some("claude".into()),
            model: Some("sonnet".into()),
            project_path: Some(folder.into()),
            tokens: TokenCounts {
                input: Some(10),
                output: Some(5),
                cached_read: None,
                cached_write: None,
                reasoning: None,
            },
            cost: Some(UsageCost {
                amount,
                currency: currency.into(),
            }),
            cost_is_prompt_level: false,
            source: "acp".into(),
        };
        let day = 86_400_000;
        let turns = [
            turn(0, "/b", "USD", 1.0),
            turn(day, "/b", "USD", 0.5),
            turn(day, "/a", "credits", 2.0),
        ];
        let stats = aggregate_usage(&turns, UsageGroupBy::Folder, None);
        assert_eq!(stats.rows.len(), 2);
        assert_eq!(stats.rows[0].key, "/a");
        assert_eq!(stats.rows[1].key, "/b");
        assert_eq!(stats.rows[1].tokens.input_tokens, 20);
        assert_eq!(stats.rows[1].costs[0].amount, 1.5);
        assert_eq!(stats.costs.len(), 2);

        let by_day = aggregate_usage(&turns, UsageGroupBy::Day, Some(day));
        assert_eq!(by_day.rows.len(), 1);
        assert_eq!(by_day.rows[0].turns, 2);
    }

    #[test]
    fn codex_quota_token_count_and_model_usage_are_normalized() {
        let token_count = serde_json::json!({
            "totalTokens": 2500,
            "inputTokens": 1500,
            "cachedInputTokens": 500,
            "cacheWriteInputTokens": 0,
            "outputTokens": 450,
            "reasoningOutputTokens": 50
        });
        let meta = serde_json::json!({
            "quota": {
                "token_count": token_count,
                "model_usage": [{"model": "model-id", "token_count": token_count}]
            }
        });
        let parsed = parse_meta_usage(meta.as_object().unwrap());
        assert_eq!(parsed.model.as_deref(), Some("model-id"));
        assert_eq!(
            parsed.tokens,
            Some(TokenCounts {
                input: Some(1500),
                output: Some(450),
                cached_read: Some(500),
                cached_write: Some(0),
                reasoning: Some(50),
            })
        );
        let plain = serde_json::json!({"quota": {"token_count": token_count}});
        assert_eq!(
            parse_meta_usage(plain.as_object().unwrap()).tokens,
            parsed.tokens
        );

        let split = serde_json::json!({
            "quota": {
                "token_count": {"inputTokens": 1500, "outputTokens": 450},
                "model_usage": [
                    {"model": "model-a", "token_count": {"inputTokens": 1000, "outputTokens": 300}},
                    {"model": "model-b", "token_count": {"inputTokens": 500, "outputTokens": 150}}
                ]
            }
        });
        let parsed = parse_meta_usage(split.as_object().unwrap());
        assert_eq!(parsed.tokens.unwrap().input, Some(1500));
        assert_eq!(parsed.model, None);
        assert_eq!(parsed.models.len(), 2);
        assert_eq!(parsed.models[0].model.as_deref(), Some("model-a"));
        assert_eq!(parsed.models[1].tokens.input, Some(500));
    }

    #[test]
    fn logical_prompt_turns_count_once_across_model_rows() {
        let turn = |session: &str, model: &str, input: u64, key: &str, cost: Option<f64>| {
            UsageTurnRecord {
                session_id: session.into(),
                turn_id: format!("{key}:{model}"),
                turn_key: key.into(),
                recorded_at_ms: 0,
                agent: Some("claude".into()),
                model: Some(model.into()),
                project_path: Some("/repo".into()),
                tokens: TokenCounts {
                    input: Some(input),
                    ..TokenCounts::default()
                },
                cost: cost.map(|amount| UsageCost {
                    amount,
                    currency: "USD".into(),
                }),
                cost_is_prompt_level: true,
                source: "acp".into(),
            }
        };
        let turns = [
            turn("s", "a", 60, "1", Some(1.0)),
            turn("s", "b", 40, "1", None),
            turn("s", "a", 30, "2", Some(0.5)),
            turn("other", "a", 10, "1", Some(0.25)),
        ];
        let by_day = aggregate_usage(&turns, UsageGroupBy::Day, None);
        assert_eq!(by_day.rows[0].turns, 3);
        assert_eq!(by_day.rows[0].tokens.input_tokens, 140);
        assert_eq!(by_day.rows[0].costs[0].amount, 1.75);
        assert_eq!(by_day.costs[0].amount, 1.75);

        let by_model = aggregate_usage(&turns, UsageGroupBy::Model, None);
        let model_a = by_model.rows.iter().find(|r| r.key == "a").unwrap();
        let model_b = by_model.rows.iter().find(|r| r.key == "b").unwrap();
        assert_eq!(model_a.turns, 3);
        assert_eq!(model_b.turns, 1);
        assert!(model_a.costs.is_empty());
        assert!(model_b.costs.is_empty());
        assert_eq!(by_model.costs[0].amount, 1.75);
    }

    #[test]
    fn reasoning_tokens_are_parsed_as_a_separate_counter() {
        let typed = serde_json::json!({
            "inputTokens": 1500,
            "outputTokens": 450,
            "thoughtTokens": 50
        });
        let tokens = tokens_from_acp_usage(&typed).unwrap();
        assert_eq!(tokens.reasoning, Some(50));
        assert_eq!(tokens.output, Some(450));

        let zero = serde_json::json!({"thoughtTokens": 0});
        assert_eq!(tokens_from_acp_usage(&zero).unwrap().reasoning, Some(0));
        let absent = serde_json::json!({"inputTokens": 10});
        assert_eq!(tokens_from_acp_usage(&absent).unwrap().reasoning, None);

        let quota = serde_json::json!({
            "quota": {"token_count": {
                "inputTokens": 1500, "outputTokens": 450, "reasoningOutputTokens": 50
            }}
        });
        assert_eq!(
            parse_meta_usage(quota.as_object().unwrap())
                .tokens
                .unwrap()
                .reasoning,
            Some(50)
        );
    }

    #[test]
    fn cost_window_parses_labels_and_durations() {
        assert_eq!(CostWindow::default(), CostWindow::SevenDays);
        assert_eq!(CostWindow::parse("24h"), Some(CostWindow::Day));
        assert_eq!(CostWindow::parse("7d"), Some(CostWindow::SevenDays));
        assert_eq!(CostWindow::parse("30d"), Some(CostWindow::ThirtyDays));
        assert_eq!(CostWindow::parse("1y"), None);
        assert_eq!(CostWindow::Day.millis(), 24 * 60 * 60 * 1000);
        assert_eq!(CostWindow::SevenDays.as_str(), "7d");
    }

    #[test]
    fn cost_format_uses_symbols_and_named_currencies() {
        assert_eq!(
            format_cost(&UsageCost {
                amount: 1.5,
                currency: "USD".into()
            }),
            "$1.50"
        );
        assert_eq!(
            format_cost(&UsageCost {
                amount: 2.0,
                currency: "credits".into()
            }),
            "2.00 credits"
        );
    }
}
