//! Hidden `aoe __extract-session-id` subcommand.

use std::io::Read;

use anyhow::{anyhow, Result};
use clap::Args;

const STDIN_BYTE_CAP: u64 = 1 << 20;
const MAX_ANCESTORS: usize = 64;

#[derive(Args)]
pub struct ExtractSessionIdArgs {
    #[arg(long, value_enum, default_value = "session-id")]
    field: crate::agents::HookIdentityField,
    /// Binary of the agent whose hook fired this. Refused when the pane runs a different agent.
    #[arg(long)]
    agent: Option<String>,
}

pub async fn run(args: ExtractSessionIdArgs) -> Result<()> {
    let Ok(instance_id) = std::env::var("AOE_INSTANCE_ID") else {
        return Ok(());
    };
    if let Err(e) = crate::session::validate_instance_id(&instance_id) {
        tracing::debug!(
            target: "hooks.session_id",
            "rejecting unsafe AOE_INSTANCE_ID: {e}"
        );
        return Ok(());
    }
    if !publisher_is_pane_agent(
        args.agent.as_deref(),
        std::env::var("AOE_AGENT_BIN").ok().as_deref(),
    ) {
        tracing::debug!(
            target: "hooks.session_id",
            "ignoring hook from an agent other than the pane's"
        );
        return Ok(());
    }
    if !fired_by_pane_agent() {
        tracing::debug!(
            target: "hooks.session_id",
            "ignoring hook from a nested agent process"
        );
        return Ok(());
    }
    let source = match std::env::var(crate::hooks::SESSION_SOURCE_ENV) {
        Ok(source) => Some(source),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => return Ok(()),
    };
    if let Err(e) = run_inner(
        std::io::stdin().lock(),
        &instance_id,
        args.field,
        source.as_deref(),
    ) {
        tracing::debug!(target: "hooks.session_id", "extract failed: {e}");
    }
    Ok(())
}

/// A nested agent of another kind (Claude's Bash tool running `codex exec`, say) inherits the
/// pane's `AOE_*` environment, and the ancestor walk only counts copies of the pane's own binary.
/// A hook that names its agent is accepted only from that agent's pane; an unnamed hook (an install
/// predating `--agent`) or a pane without `AOE_AGENT_BIN` keeps the walk as its only guard.
/// A pane an earlier release launched under a retired binary name is that agent's too.
fn publisher_is_pane_agent(publisher: Option<&str>, pane_agent: Option<&str>) -> bool {
    match (publisher, pane_agent.filter(|agent| !agent.is_empty())) {
        (Some(publisher), Some(pane_agent)) => {
            publisher == pane_agent
                || crate::agents::retired_binaries(publisher).contains(&pane_agent)
        }
        _ => true,
    }
}

fn agent_names_for_walk<'a>(agent_bin: &'a str, program: Option<&'a str>) -> Vec<&'a str> {
    let mut names = vec![agent_bin];
    for agent in crate::agents::AGENTS
        .iter()
        .chain(crate::plugin::bundled_agents::definitions())
    {
        if agent.binary == agent_bin {
            for fallback in agent.fallback_binaries {
                if !fallback.is_empty() && !names.contains(fallback) {
                    names.push(fallback);
                }
            }
        }
    }
    if let Some(program) = program.filter(|program| !program.is_empty()) {
        if !names.contains(&program) {
            names.push(program);
        }
    }
    names
}

fn fired_by_pane_agent() -> bool {
    let agent_pid = std::env::var("AOE_AGENT_PID")
        .ok()
        .and_then(|pid| pid.parse().ok());
    let agent_bin = std::env::var("AOE_AGENT_BIN")
        .ok()
        .filter(|bin| !bin.is_empty());
    let (Some(agent_pid), Some(agent_bin)) = (agent_pid, agent_bin) else {
        return true;
    };
    // A launch under another name (`company-codex` running Codex) is the agent too.
    let program = std::env::var("AOE_AGENT_PROGRAM")
        .ok()
        .filter(|program| !program.is_empty() && *program != agent_bin);
    let names = agent_names_for_walk(&agent_bin, program.as_deref());
    walk_reaches_single_agent(
        std::os::unix::process::parent_id(),
        agent_pid,
        &names,
        crate::process::parent_and_argv0,
    )
}

/// Whether the walk from the hook up to the launched agent meets at most one process named like
/// the agent, i.e. the hook was fired by the pane's own agent rather than a nested copy.
fn walk_reaches_single_agent(
    start: u32,
    agent_pid: u32,
    agent_names: &[&str],
    parent_and_argv0: impl Fn(u32) -> Option<(u32, String)>,
) -> bool {
    let mut pid = start;
    let mut agents = 0;
    for hop in 0..MAX_ANCESTORS {
        let Some((ppid, argv0)) = parent_and_argv0(pid) else {
            return hop == 0;
        };
        if std::path::Path::new(&argv0)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| agent_names.contains(&name))
        {
            agents += 1;
        }
        if pid == agent_pid {
            return agents <= 1;
        }
        if ppid == 0 || ppid == pid {
            return false;
        }
        pid = ppid;
    }
    false
}

const HERMES_STDIN_BYTE_CAP: u64 = 64 << 20;

#[derive(Clone, Copy)]
enum IdentityPart {
    Root,
    Extra,
    String,
    Discard,
}

impl<'de> serde::de::DeserializeSeed<'de> for IdentityPart {
    type Value = serde_json::Value;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for IdentityPart {
    type Value = serde_json::Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }
    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
        Ok(if matches!(self, Self::String) && value.len() <= 256 {
            serde_json::Value::String(value.to_owned())
        } else {
            serde_json::Value::Null
        })
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        while seq.next_element_seed(Self::Discard)?.is_some() {}
        Ok(serde_json::Value::Null)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut selected = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let part = match (self, key.as_str()) {
                (Self::Root, "session_id") | (Self::Extra, "platform") => Self::String,
                (Self::Root, "extra") => Self::Extra,
                _ => Self::Discard,
            };
            let value = map.next_value_seed(part)?;
            if !matches!(part, Self::Discard) {
                selected.insert(key, value);
            }
        }
        Ok(if matches!(self, Self::Root | Self::Extra) {
            serde_json::Value::Object(selected)
        } else {
            serde_json::Value::Null
        })
    }
}

fn read_hermes_identity<R: Read>(stdin: R) -> Result<serde_json::Value> {
    use serde::de::DeserializeSeed;
    let mut limited = stdin.take(HERMES_STDIN_BYTE_CAP + 1);
    let value = {
        let mut parser =
            serde_json::Deserializer::from_reader(std::io::BufReader::new(&mut limited));
        let value = IdentityPart::Root.deserialize(&mut parser)?;
        parser.end()?;
        value
    };
    if limited.limit() == 0 {
        return Err(anyhow!("Hermes hook payload exceeds 64 MiB"));
    }
    Ok(value)
}

fn run_inner<R: Read>(
    stdin: R,
    instance_id: &str,
    field: crate::agents::HookIdentityField,
    source: Option<&str>,
) -> Result<()> {
    let value = if matches!(
        field,
        crate::agents::HookIdentityField::HermesForegroundSessionId
    ) {
        read_hermes_identity(stdin)?
    } else {
        let mut buf = String::new();
        stdin.take(STDIN_BYTE_CAP).read_to_string(&mut buf)?;
        serde_json::from_str(&buf)?
    };
    let sid = match field {
        crate::agents::HookIdentityField::SessionId => value
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("payload has no top-level string session_id"))?,
        crate::agents::HookIdentityField::ConversationIdOrSessionId => value
            .get("conversation_id")
            .and_then(|v| v.as_str())
            .or_else(|| value.get("session_id").and_then(|v| v.as_str()))
            .ok_or_else(|| {
                anyhow!("payload has no top-level string conversation_id or session_id")
            })?,
        crate::agents::HookIdentityField::HermesForegroundSessionId => {
            hermes_foreground_session_id(&value)
                .ok_or_else(|| anyhow!("payload is not from the Hermes foreground agent"))?
        }
    };
    if !crate::session::capture::is_valid_session_id(sid) {
        return Err(anyhow!("payload contains an unsafe native session id"));
    }
    crate::hooks::write_session_id_via_guard(instance_id, sid, source)
}

/// The CLI or TUI foreground agent reports `platform: cli` or `tui` and a `YYYYMMDD_HHMMSS_<hex>`
/// id. Subagents report `subagent` and side tasks use `bg_` or `preview_` ids; any other shape is
/// refused, so a Hermes change stops capture instead of adopting a foreign conversation.
fn hermes_foreground_session_id(value: &serde_json::Value) -> Option<&str> {
    let platform = value.pointer("/extra/platform").and_then(|v| v.as_str());
    if !matches!(platform, Some("cli" | "tui")) {
        return None;
    }
    let sid = value.get("session_id")?.as_str()?;
    let mut parts = sid.splitn(3, '_');
    let (date, time, hex) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_digit());
    let lower_hex = !hex.is_empty()
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (digits(date, 8) && digits(time, 6) && lower_hex).then_some(sid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::test_support::BaseGuard;

    #[test]
    fn hermes_stream_validates_ignored_values_and_last_members() {
        let valid = r#"{"session_id":"20261002_231100_d4e5f6","extra":{"platform":"cli""#;
        for (suffix, accepted) in [
            (
                r#", "unused": {"session_id":"foreign","platform":"subagent"}}}"#,
                true,
            ),
            (r#"},"session_id":null}"#, false),
            (r#"},"session_id":[]}"#, false),
            (r#"},"extra":{}}"#, false),
            (r#"},"extra":null}"#, false),
            (r#", "platform":null}}"#, false),
            (r#"},"unused":"\uD800"}"#, false),
            (r#"},"unused":1e999}"#, false),
            (r#"}} {}"#, false),
            (r#"}} garbage"#, false),
        ] {
            let payload = format!("{valid}{suffix}");
            let result = read_hermes_identity(payload.as_bytes());
            let identity = result.as_ref().ok().and_then(hermes_foreground_session_id);
            assert_eq!(
                identity,
                accepted.then_some("20261002_231100_d4e5f6"),
                "{payload}: {result:?}"
            );
        }
        let mut invalid_utf8 = format!("{valid}}},\"unused\":\"").into_bytes();
        invalid_utf8.push(0xff);
        invalid_utf8.extend_from_slice(b"\"}");
        assert!(read_hermes_identity(invalid_utf8.as_slice()).is_err());
        let deep = format!(
            "{valid}}},\"unused\":{}0{}}}",
            "[".repeat(150),
            "]".repeat(150)
        );
        assert!(read_hermes_identity(deep.as_bytes()).is_err());
        let duplicate = br#"{"session_id":null,"session_id":"20261002_231100_d4e5f6","extra":null,"extra":{"platform":null,"platform":"tui"}}"#;
        let value = read_hermes_identity(duplicate.as_slice()).unwrap();
        assert_eq!(
            hermes_foreground_session_id(&value),
            Some("20261002_231100_d4e5f6")
        );
    }

    #[test]
    fn hermes_transport_boundary_and_infinite_whitespace() {
        let prefix = br#"{"session_id":"20261002_231100_d4e5f6","extra":{"platform":"cli"}}"#;
        for extra in [0, 1] {
            let padding = HERMES_STDIN_BYTE_CAP - prefix.len() as u64 + extra;
            let input = prefix.as_slice().chain(std::io::repeat(b' ').take(padding));
            let result = read_hermes_identity(input);
            if extra == 0 {
                assert_eq!(
                    hermes_foreground_session_id(&result.unwrap()),
                    Some("20261002_231100_d4e5f6")
                );
            } else {
                assert!(result.is_err());
            }
        }
        let mut input = prefix.as_slice().chain(std::io::repeat(b' '));
        assert!(read_hermes_identity(&mut input).is_err());
        let mut byte = [0];
        assert_eq!(input.read(&mut byte).unwrap(), 1);
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn hermes_large_history_replaces_existing_identity() {
        let (_g, base, _tmp) = BaseGuard::ready();
        let field = crate::agents::HookIdentityField::HermesForegroundSessionId;
        let old = "20261001_231100_a1b2c3";
        let new = "20261002_231100_d4e5f6";
        let source = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let small =
            serde_json::json!({"session_id": old, "extra": {"platform": "cli"}}).to_string();
        for source in [None, Some(source)] {
            run_inner(small.as_bytes(), "large_hermes", field, source).unwrap();
            let large = serde_json::json!({"session_id": new, "extra": {"platform": "cli", "conversation_history": [{"role": "user", "content": "x".repeat(1_200_000)}]}}).to_string();
            run_inner(large.as_bytes(), "large_hermes", field, source).unwrap();
            let actual = match source {
                Some(source) => read_suffixed_sidecar(&base, "large_hermes", source),
                None => read_sidecar(&base, "large_hermes"),
            };
            assert_eq!(actual.as_deref(), Some(new));
        }
    }

    #[test]
    fn a_named_publisher_only_writes_from_its_own_agents_pane() {
        for (publisher, pane_agent, accepted) in [
            (Some("codex"), Some("codex"), true),
            // `codex exec` under a Claude pane, and `claude -p` under a Codex pane.
            (Some("codex"), Some("claude"), false),
            (Some("claude"), Some("codex"), false),
            // A Cursor pane an earlier release launched as `agent`, and Grok's `agent` never.
            (Some("cursor-agent"), Some("agent"), true),
            (Some("grok"), Some("agent"), false),
            // Panes launched before `AOE_AGENT_BIN`, and installs predating `--agent`.
            (Some("codex"), None, true),
            (Some("codex"), Some(""), true),
            (None, Some("claude"), true),
        ] {
            assert_eq!(
                publisher_is_pane_agent(publisher, pane_agent),
                accepted,
                "{publisher:?} in {pane_agent:?}"
            );
        }
    }
    use std::os::unix::fs::PermissionsExt;

    const UUID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const OTHER: &str = "11111111-2222-3333-4444-555555555555";

    fn extract(payload: &str, instance_id: &str) -> Result<()> {
        run_inner(
            payload.as_bytes(),
            instance_id,
            crate::agents::HookIdentityField::SessionId,
            None,
        )
    }

    fn read_sidecar(base: &std::path::Path, instance_id: &str) -> Option<String> {
        std::fs::read_to_string(base.join(instance_id).join("session_id")).ok()
    }

    #[test]
    fn only_the_pane_agent_owns_the_hook() {
        type Chain = &'static [(u32, u32, &'static str)];
        let cases: [(&str, u32, Chain, bool); 7] = [
            ("direct launch", 9, &[(10, 9, "sh"), (9, 1, "claude")], true),
            (
                "wrapper runs the agent as a child",
                8,
                &[(10, 9, "sh"), (9, 8, "/opt/bin/claude"), (8, 1, "/bin/sh")],
                true,
            ),
            (
                "nested agent from the shell tool",
                7,
                &[
                    (10, 9, "sh"),
                    (9, 8, "claude"),
                    (8, 7, "bash"),
                    (7, 1, "claude"),
                ],
                false,
            ),
            (
                "nested agent under a wrapper",
                6,
                &[
                    (10, 9, "sh"),
                    (9, 8, "claude"),
                    (8, 7, "bash"),
                    (7, 6, "claude"),
                    (6, 1, "sh"),
                ],
                false,
            ),
            (
                "detached from the launched pid",
                7,
                &[(10, 9, "sh"), (9, 1, "claude"), (1, 0, "init")],
                false,
            ),
            ("unreadable ancestor", 7, &[(10, 9, "sh")], false),
            ("process table unavailable", 7, &[], true),
        ];
        for (name, agent_pid, chain, owned) in cases {
            let table: std::collections::HashMap<u32, (u32, String)> = chain
                .iter()
                .map(|(pid, ppid, argv0)| (*pid, (*ppid, argv0.to_string())))
                .collect();
            let lookup = |pid| table.get(&pid).cloned();
            assert_eq!(
                walk_reaches_single_agent(10, agent_pid, &["claude"], lookup),
                owned,
                "{name}"
            );
        }
    }

    /// `company-codex` can be Codex itself under another name. Its launch passes that name, so a
    /// nested `codex exec` below it is the second agent on the walk, not the first.
    #[test]
    fn a_renamed_outer_agent_still_counts_on_the_walk() {
        type Chain = &'static [(u32, u32, &'static str)];
        let renamed: &[&str] = &["codex", "company-codex"];
        let cases: [(&str, &[&str], u32, Chain, bool); 4] = [
            (
                "the renamed outer agent publishes",
                renamed,
                9,
                &[(10, 9, "sh"), (9, 1, "/opt/bin/company-codex")],
                true,
            ),
            (
                "nested codex exec under the renamed outer agent",
                renamed,
                7,
                &[
                    (10, 9, "sh"),
                    (9, 8, "codex"),
                    (8, 7, "bash"),
                    (7, 1, "/opt/bin/company-codex"),
                ],
                false,
            ),
            (
                "a wrapper script that runs codex as a child",
                renamed,
                8,
                &[(10, 9, "sh"), (9, 8, "codex"), (8, 1, "/bin/sh")],
                true,
            ),
            (
                // What the walk saw before the launch named its program.
                "without the program name the nested codex passed",
                &["codex"],
                7,
                &[
                    (10, 9, "sh"),
                    (9, 8, "codex"),
                    (8, 7, "bash"),
                    (7, 1, "/opt/bin/company-codex"),
                ],
                true,
            ),
        ];
        for (name, names, agent_pid, chain, owned) in cases {
            let table: std::collections::HashMap<u32, (u32, String)> = chain
                .iter()
                .map(|(pid, ppid, argv0)| (*pid, (*ppid, argv0.to_string())))
                .collect();
            let lookup = |pid| table.get(&pid).cloned();
            assert_eq!(
                walk_reaches_single_agent(10, agent_pid, names, lookup),
                owned,
                "{name}"
            );
        }
    }

    /// Cursor declares both `agent` and `cursor-agent`; a mixed-name parent and
    /// child (`agent` -> `cursor-agent` or `cursor-agent` -> `agent`) must both
    /// be counted as nested agents regardless of which binary launched the pane.
    #[test]
    fn cursor_walk_recognizes_both_declared_binary_names_in_mixed_parent_child() {
        type Chain = &'static [(u32, u32, &'static str)];
        let primary_only_env = agent_names_for_walk("agent", None);
        let fallback_env = agent_names_for_walk("agent", Some("cursor-agent"));
        assert_eq!(primary_only_env, ["agent", "cursor-agent"]);
        assert_eq!(fallback_env, ["agent", "cursor-agent"]);

        let cases: [(&str, &[&str], u32, Chain, bool); 6] = [
            (
                "direct agent publishes",
                &primary_only_env,
                9,
                &[(10, 9, "sh"), (9, 1, "/usr/local/bin/agent")],
                true,
            ),
            (
                "direct cursor-agent publishes",
                &fallback_env,
                9,
                &[(10, 9, "sh"), (9, 1, "/usr/local/bin/cursor-agent")],
                true,
            ),
            (
                "nested cursor-agent under agent is rejected",
                &primary_only_env,
                7,
                &[
                    (10, 9, "sh"),
                    (9, 8, "cursor-agent"),
                    (8, 7, "bash"),
                    (7, 1, "/usr/local/bin/agent"),
                ],
                false,
            ),
            (
                "nested agent under cursor-agent is rejected",
                &fallback_env,
                7,
                &[
                    (10, 9, "sh"),
                    (9, 8, "agent"),
                    (8, 7, "bash"),
                    (7, 1, "/usr/local/bin/cursor-agent"),
                ],
                false,
            ),
            (
                "nested cursor-agent under cursor-agent is rejected",
                &fallback_env,
                7,
                &[
                    (10, 9, "sh"),
                    (9, 8, "cursor-agent"),
                    (8, 7, "bash"),
                    (7, 1, "/usr/local/bin/cursor-agent"),
                ],
                false,
            ),
            (
                "nested agent under agent is rejected",
                &primary_only_env,
                7,
                &[
                    (10, 9, "sh"),
                    (9, 8, "agent"),
                    (8, 7, "bash"),
                    (7, 1, "/usr/local/bin/agent"),
                ],
                false,
            ),
        ];
        for (name, names, agent_pid, chain, owned) in cases {
            let table: std::collections::HashMap<u32, (u32, String)> = chain
                .iter()
                .map(|(pid, ppid, argv0)| (*pid, (*ppid, argv0.to_string())))
                .collect();
            let lookup = |pid| table.get(&pid).cloned();
            assert_eq!(
                walk_reaches_single_agent(10, agent_pid, names, lookup),
                owned,
                "{name}"
            );
        }
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn accepted_payloads_write_the_top_level_session_id() {
        let (_g, base, _tmp) = BaseGuard::ready();
        const UPPER: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";
        const OPAQUE: &str = "conversation_opaque.123";
        let cases: [(&str, String, &str); 6] = [
            (
                "compact",
                format!(r#"{{"session_id":"{UUID}","cwd":"/x"}}"#),
                UUID,
            ),
            (
                "multi_line",
                format!("{{\n  \"session_id\":\"{UUID}\",\n  \"cwd\":\"/x\"\n}}"),
                UUID,
            ),
            ("uppercase", format!(r#"{{"session_id":"{UPPER}"}}"#), UPPER),
            ("opaque", format!(r#"{{"session_id":"{OPAQUE}"}}"#), OPAQUE),
            (
                "top_level_beats_nested",
                format!(r#"{{"context":{{"session_id":"{OTHER}"}},"session_id":"{UUID}"}}"#),
                UUID,
            ),
            (
                "prompt_injection",
                format!(r#"{{"session_id":"{UUID}","prompt":"\"session_id\":\"{OTHER}\""}}"#),
                UUID,
            ),
        ];
        for (name, payload, expected) in cases {
            extract(&payload, name).unwrap();
            assert_eq!(
                read_sidecar(&base, name).as_deref(),
                Some(expected),
                "{name}"
            );
        }
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn rejected_payloads_write_no_sidecar() {
        let (_g, base, _tmp) = BaseGuard::ready();
        let oversized = "x".repeat(STDIN_BYTE_CAP as usize * 2);
        let cases: [(&str, &str, &str); 6] = [
            ("no_sid", r#"{"cwd":"/x","other":"value"}"#, "session_id"),
            ("non_string", r#"{"session_id":12345}"#, "session_id"),
            ("unsafe_id", r#"{"session_id":"unsafe id;rm"}"#, "unsafe"),
            ("malformed", "not json {{{", ""),
            ("empty", "", ""),
            ("oversized", oversized.as_str(), ""),
        ];
        for (name, payload, needle) in cases {
            let err = extract(payload, name).unwrap_err().to_string();
            assert!(err.contains(needle), "{name}: {err}");
            assert!(read_sidecar(&base, name).is_none(), "{name}: {err}");
        }
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn conversation_identity_prefers_conversation_id_and_falls_back() {
        let (_g, base, _tmp) = BaseGuard::ready();
        let conversation = "conversation_opaque.123";
        let field = crate::agents::HookIdentityField::ConversationIdOrSessionId;

        let payload = format!(r#"{{"conversation_id":"{conversation}","session_id":"{OTHER}"}}"#);
        run_inner(payload.as_bytes(), "conversation_preferred", field, None).unwrap();
        assert_eq!(
            read_sidecar(&base, "conversation_preferred").as_deref(),
            Some(conversation)
        );

        let fallback = format!(r#"{{"session_id":"{OTHER}"}}"#);
        run_inner(fallback.as_bytes(), "conversation_fallback", field, None).unwrap();
        assert_eq!(
            read_sidecar(&base, "conversation_fallback").as_deref(),
            Some(OTHER)
        );
    }

    /// Hermes runs delegated subagents and side tasks in the pane's own process, firing the same
    /// hooks with their own ids; only the foreground agent's id may be adopted.
    #[test]
    #[serial_test::serial(hook_base)]
    fn hermes_identity_accepts_only_the_cli_foreground_agent() {
        let (_g, base, _tmp) = BaseGuard::ready();
        const FOREGROUND: &str = "20261001_231100_a1b2c3";
        let field = crate::agents::HookIdentityField::HermesForegroundSessionId;
        for (name, sid, platform, accepted) in [
            ("hermes_foreground", FOREGROUND, Some("cli"), true),
            ("hermes_subagent", FOREGROUND, Some("subagent"), false),
            ("hermes_background", "bg_231100_a1b2c3", Some("cli"), false),
            ("hermes_tui", FOREGROUND, Some("tui"), true),
            ("hermes_tui_preview", "preview_a1b2c3", Some("tui"), false),
            ("hermes_no_platform", FOREGROUND, None, false),
            (
                "hermes_short_date",
                "2026101_231100_a1b2c3",
                Some("cli"),
                false,
            ),
            (
                "hermes_upper_hex",
                "20261001_231100_A1B2C3",
                Some("cli"),
                false,
            ),
            ("hermes_no_hex", "20261001_231100_", Some("cli"), false),
        ] {
            let extra = platform.map_or_else(
                || "{}".to_string(),
                |platform| format!(r#"{{"platform":"{platform}"}}"#),
            );
            let payload = format!(r#"{{"session_id":"{sid}","extra":{extra}}}"#);
            assert_eq!(
                run_inner(payload.as_bytes(), name, field, None).is_ok(),
                accepted,
                "{name}"
            );
            assert_eq!(
                read_sidecar(&base, name).as_deref(),
                accepted.then_some(sid),
                "{name}"
            );
        }
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn does_not_hang_on_infinite_stdin() {
        struct InfiniteReader;
        impl Read for InfiniteReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                buf.fill(b'x');
                Ok(buf.len())
            }
        }
        let (_g, base, _tmp) = BaseGuard::ready();
        let result = run_inner(
            InfiniteReader,
            "infinite",
            crate::agents::HookIdentityField::SessionId,
            None,
        );
        assert!(result.is_err(), "should reject after the 1 MiB cap");
        assert!(read_sidecar(&base, "infinite").is_none());
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn extract_uses_dir_guard_with_symlink_decoy() {
        let (_g, base, tmp) = BaseGuard::ready();
        let decoy = tmp.path().join("decoy_session_id");
        std::fs::write(&decoy, b"do not overwrite").unwrap();
        let inst = "decoy_leaf";
        std::fs::create_dir(base.join(inst)).unwrap();
        std::fs::set_permissions(base.join(inst), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&decoy, base.join(inst).join("session_id")).unwrap();
        let payload = format!(r#"{{"session_id":"{UUID}"}}"#);
        let _ = extract(&payload, inst);
        assert_eq!(
            std::fs::read_to_string(&decoy).unwrap(),
            "do not overwrite",
            "decoy bytes must be intact"
        );
    }

    fn read_suffixed_sidecar(
        base: &std::path::Path,
        instance_id: &str,
        source: &str,
    ) -> Option<String> {
        std::fs::read_to_string(base.join(instance_id).join(format!("session_id.{source}"))).ok()
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn canonical_source_routes_to_suffixed_leaf() {
        let (_g, base, _tmp) = BaseGuard::ready();
        let source = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let payload = r#"{"session_id":"11111111-2222-3333-4444-555555555555"}"#;
        run_inner(
            payload.as_bytes(),
            "sourced",
            crate::agents::HookIdentityField::SessionId,
            Some(source),
        )
        .unwrap();
        assert_eq!(
            read_suffixed_sidecar(&base, "sourced", source).as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert!(
            read_sidecar(&base, "sourced").is_none(),
            "a sourced write must not touch the default leaf"
        );
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn non_canonical_source_refuses_the_write() {
        let (_g, base, _tmp) = BaseGuard::ready();
        let payload = r#"{"session_id":"11111111-2222-3333-4444-555555555555"}"#;
        let err = run_inner(
            payload.as_bytes(),
            "bad_source",
            crate::agents::HookIdentityField::SessionId,
            Some("not-a-uuid"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("UUID"), "got: {err}");
        assert!(read_sidecar(&base, "bad_source").is_none());
    }
}
