//! What a plugin's page answers to a search in the command palette (`[[ui]] search`).

use std::time::Duration;

use aoe_plugin_api::{deep_link_value_ok, PluginManifest, ProviderCall};
use serde_json::{json, Map, Value};

use crate::acp::approvals::hides_display;
use crate::daemon::{PluginSearchResult, PluginSearchResults, PluginSearchStatus};
use crate::plugin::provider_call::{dispatch, ProviderCallError};
use crate::plugin::worker_call::WorkerCall;
use crate::plugin::worker_requests::WorkerRef;
use crate::session::{Config, BIDI_CONTROL_CHARS};
use crate::time::Timestamp;

const MAX_RESULTS: usize = 50;
const MIN_QUERY_CHARS: usize = 2;
const MAX_QUERY_CHARS: usize = 200;
/// The palette waits for the answer, so a longer declared limit does not count.
const TIMEOUT: Duration = Duration::from_secs(2);
/// Room for `MAX_RESULTS` with texts of full length in Chinese or Japanese, three bytes a character.
const MAX_BYTES: usize = 128 * 1024;

/// Asks the active plugin `plugin_id` what its page `page_id` has for `query`. A page that its
/// setting hides, or may hide, has nothing, and its plugin doesn't hear of the text.
pub async fn search_active(
    caller: &dyn WorkerCall,
    plugin_id: &str,
    page_id: &str,
    query: &str,
) -> Result<PluginSearchResults, ProviderCallError> {
    let registry = crate::plugin::registry();
    let plugin = registry
        .active()
        .find(|p| p.id() == plugin_id)
        .ok_or(ProviderCallError::NotActive)?;
    if let Some(setting) = plugin.page_setting(page_id) {
        let config = tokio::task::spawn_blocking(Config::load).await;
        let is_shown = match config.map_err(anyhow::Error::from).flatten() {
            Ok(config) => plugin.bool_setting(&config, setting),
            Err(error) => {
                tracing::warn!(target: "plugin.host", plugin = plugin_id, page = page_id, "no plugin search, config unreadable: {error:#}");
                false
            }
        };
        if !is_shown {
            return Ok(PluginSearchResults::default());
        }
    }
    let worker = WorkerRef {
        plugin_id,
        manifest_hash: &plugin.manifest_hash,
    };
    search(caller, worker, &plugin.manifest, page_id, query).await
}

async fn search(
    caller: &dyn WorkerCall,
    worker: WorkerRef<'_>,
    manifest: &PluginManifest,
    page_id: &str,
    query: &str,
) -> Result<PluginSearchResults, ProviderCallError> {
    let declared = manifest
        .page_search(page_id)
        .ok_or(ProviderCallError::Undeclared)?;
    let query: String = query.trim().chars().take(MAX_QUERY_CHARS).collect();
    if query.chars().count() < MIN_QUERY_CHARS {
        return Ok(PluginSearchResults::default());
    }
    let call = ProviderCall {
        name: declared.name.clone(),
        timeout_ms: declared.timeout_ms.min(TIMEOUT.as_millis() as u64),
        max_bytes: declared.max_bytes.min(MAX_BYTES),
    };
    let plugin_id = worker.plugin_id;
    let params = json!({ "page_id": page_id, "query": query, "limit": MAX_RESULTS });
    let answer = dispatch(caller, worker, &call, params).await;
    // The typed text stays out of the log.
    answer
        .and_then(|answer| checked(&answer).ok_or(ProviderCallError::MissingResults))
        .inspect_err(|error| {
            tracing::warn!(target: "plugin.host", plugin = plugin_id, page = page_id, %error, "plugin search failed");
        })
}

fn checked(answer: &Value) -> Option<PluginSearchResults> {
    let results = answer.get("results")?.as_array()?.iter();
    let results: Vec<_> = results
        .filter_map(|result| checked_result(result.as_object()?))
        .take(MAX_RESULTS)
        .collect();
    let total = answer.get("total").and_then(Value::as_u64).unwrap_or(0);
    Some(PluginSearchResults {
        total: usize::try_from(total)
            .unwrap_or(usize::MAX)
            .max(results.len()),
        results,
    })
}

fn checked_result(result: &Map<String, Value>) -> Option<PluginSearchResult> {
    let text = |key: &str, max: usize| plain_text(result.get(key)?, max);
    let link = result.get("link")?.as_str()?;
    Some(PluginSearchResult {
        title: text("title", 200)?,
        link: deep_link_value_ok(link).then(|| link.to_owned())?,
        detail: text("detail", 300),
        meta: text("meta", 80),
        status: result.get("status").and_then(checked_status),
        at: result
            .get("at")
            .and_then(Value::as_str)
            .and_then(|at| Timestamp::parse_rfc3339(at).ok()),
    })
}

fn checked_status(status: &Value) -> Option<PluginSearchStatus> {
    Some(PluginSearchStatus {
        text: plain_text(status.get("text")?, 24)?,
        tone: status
            .get("tone")
            .and_then(|tone| serde_json::from_value(tone.clone()).ok()),
        icon: plain_text(status.get("icon").unwrap_or(&Value::Null), 64),
    })
}

/// `value` on one line without control characters or marks that turn the reading direction, cut at
/// `max` characters. `None` when nothing in it can be seen.
fn plain_text(value: &Value, max: usize) -> Option<String> {
    let is_unsafe = |c: char| c.is_control() || BIDI_CONTROL_CHARS.contains(&c);
    let words: Vec<String> = value
        .as_str()?
        .split_whitespace()
        .map(|word| word.chars().filter(|c| !is_unsafe(*c)).collect())
        .filter(|word: &String| !word.is_empty())
        .collect();
    let mut text = words.join(" ");
    if text.chars().all(|c| c == ' ' || hides_display(c)) {
        return None;
    }
    if let Some((cut, _)) = text.char_indices().nth(max) {
        let last = text[..cut].char_indices().next_back()?.0;
        text.truncate(last);
        text.push('…');
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::provider_call::tests::Fake;

    #[test]
    fn a_bad_result_is_left_out_and_long_or_broken_text_is_cut() {
        let mut answer = json!({
            "total": 1,
            "results": [
                { "title": "no link" },
                { "title": "bad link", "link": "a/b" },
                { "title": 7, "link": "a" },
                { "title": "\u{200b} \u{202e}", "link": "a" },
                "text",
                {
                    "title": format!("one\n\t\u{202e}two\u{1b}[31m {}", "é".repeat(300)),
                    "link": "build.w90.3",
                    "detail": ["not text"],
                    "status": { "text": "Needs you", "tone": "purple" },
                    "at": "yesterday",
                },
                { "title": "second", "link": "b", "status": "bad", "at": "2026-12-26T10:00:00Z" },
            ],
        });
        let results = answer["results"].as_array_mut().unwrap();
        results.extend(vec![json!({ "title": "more", "link": "c" }); 60]);
        let found = checked(&answer).unwrap();
        assert_eq!((found.total, found.results.len()), (50, 50));
        let (first, second) = (&found.results[0], &found.results[1]);
        assert!(first.title.starts_with("one two[31m éé"), "{first:?}");
        assert_eq!(first.title.chars().count(), 200);
        assert!(first.title.ends_with('…'));
        assert_eq!(first.detail, None);
        let status = first.status.as_ref().unwrap();
        assert_eq!((&*status.text, status.tone), ("Needs you", None));
        assert_eq!(first.at, None);
        assert_eq!((second.link.as_str(), &second.status), ("b", &None));
        assert!(second.at.is_some());
        for broken in [json!(null), json!([]), json!({ "results": "x" })] {
            assert_eq!(checked(&broken), None, "{broken}");
        }
    }

    #[tokio::test]
    async fn an_answer_counts_within_both_limits_and_with_a_list() {
        use ProviderCallError::{MissingResults, ResponseTooLarge};
        let long = |bytes| json!({ "results": [], "pad": "x".repeat(bytes) });
        let own = "timeout_ms = 9000\nmax_bytes = 900000";
        for (declared, timeout_ms, answer, error) in [
            (own, 2000, long(128 * 1024), ResponseTooLarge),
            (
                "timeout_ms = 500\nmax_bytes = 1000",
                500,
                long(1000),
                ResponseTooLarge,
            ),
            (own, 2000, json!({}), MissingResults),
        ] {
            let manifest = PluginManifest::from_toml_str(&format!(
                "id = \"acme.p\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 75\n\
                 capabilities = [\"runtime.worker\", \"search.provide\"]\n\n\
                 [runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n\n\
                 [[provider_calls]]\nname = \"find\"\n{declared}\n\n\
                 [[ui]]\nslot = \"page\"\nid = \"p\"\ntitle = \"P\"\nentry = \"x.html\"\n\
                 deep_link = true\nsearch = \"find\"\n"
            ))
            .unwrap();
            let fake = Fake::replying(Ok(answer));
            let worker = WorkerRef {
                plugin_id: "acme.p",
                manifest_hash: "sha256:h",
            };
            let found = search(&fake, worker, &manifest, "p", &"é".repeat(300)).await;
            assert_eq!(found.unwrap_err().api_code(), error.api_code());
            let calls = fake.calls.lock().unwrap();
            let (.., params, timeout) = &calls[0];
            let query = "é".repeat(MAX_QUERY_CHARS);
            let asked = json!({ "page_id": "p", "query": query, "limit": MAX_RESULTS });
            assert_eq!(params, &asked);
            assert_eq!(*timeout, Duration::from_millis(timeout_ms));
        }
    }
}
