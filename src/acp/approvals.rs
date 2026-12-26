//! Server-side approval nonces.

use std::path::Path;

use crate::git::template::lexical_normalize;
use crate::time::Timestamp;
use rand::TryRng;
use serde::{Deserialize, Serialize};

use super::state::ToolCall;

const NONCE_BYTES: usize = 16;

/// Server-generated single-use token for approval round-trip.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Nonce(pub String);

impl Default for Nonce {
    fn default() -> Self {
        Self::new()
    }
}

impl Nonce {
    pub fn new() -> Self {
        let mut buf = [0u8; NONCE_BYTES];
        rand::rng()
            .try_fill_bytes(&mut buf)
            .expect("OS rng should not fail for 16 bytes");
        Self(hex::encode_lower(&buf))
    }
}

/// Tiny hex helper local to this module to avoid pulling in a crate just for
/// nonce display.
mod hex {
    pub fn encode_lower(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xF) as usize] as char);
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecision {
    /// One-time allow, equivalent to ACP `allow_once`.
    Allow,
    /// Allow now and add a permission rule, equivalent to ACP `allow_always`.
    AllowAlways,
    /// Deny, equivalent to ACP `reject`.
    Deny,
    /// Approval was not resolved by the user, e.g. the daemon was
    /// restarted while the approval card was on screen.
    Cancelled,
}

/// One option the agent offered on `session/request_permission`, kept in
/// the order it sent them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ApprovalOption {
    pub option_id: String,
    pub name: String,
    pub kind: ApprovalOptionKind,
    /// Markdown from the request's `_meta.aoe.option_preview`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// Mirror of ACP `PermissionOptionKind`, owned here so the wire type the
/// clients see does not depend on the protocol crate's enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

/// True when the offered options are a list of answers rather than an
/// allow/deny vocabulary, so clients must render the labels and send back
/// the picked `option_id`.
pub fn is_choice_list(options: &[ApprovalOption]) -> bool {
    options.len() > 1 && options.iter().all(|o| o.kind == options[0].kind)
}

/// A pending or resolved approval for a tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approval {
    pub nonce: Nonce,
    pub tool_call: ToolCall,
    /// True for tools the structured view considers destructive (rm -rf,
    /// `git push --force`, etc.).
    pub destructive: bool,
    /// Options the agent offered.
    #[serde(default)]
    pub options: Vec<ApprovalOption>,
    /// `is_choice_list(&options)`, resolved server-side so the TUI and the
    /// web dashboard cannot disagree about which cards are answer lists.
    #[serde(default)]
    pub choice: bool,
    /// Full ExitPlanMode markdown, which `tool_call.args_preview` may truncate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub requested_at: Timestamp,
    pub resolved: Option<ResolvedApproval>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedApproval {
    pub decision: ApprovalDecision,
    pub message: Option<String>,
    pub resolved_at: Timestamp,
}

const SYSTEM_DIRS: [&str; 4] = ["/etc/", "/private/etc/", "/usr/", "/system/"];

/// Heuristic for "this tool call is destructive enough that mobile UI
/// should require long-press confirmation." `input` is the call's arguments where the caller
/// still has them: `args_preview` is cut at 16 KiB, and then its path can't be read.
pub fn is_destructive(
    tool_name: &str,
    kind: &str,
    args_preview: &str,
    input: Option<&serde_json::Value>,
) -> bool {
    let runs_command = matches!(tool_name, "Bash" | "Terminal") || kind == "execute";
    let edits_file = matches!(tool_name, "Write" | "Edit") || kind == "edit";
    let title_and_args = format!("{tool_name}\n{args_preview}").to_lowercase();

    let dangerous_command = runs_command
        && (title_and_args.contains("rm -rf")
            || title_and_args.contains("rm -fr")
            || title_and_args.contains("git push --force")
            || title_and_args.contains("git push -f ")
            || title_and_args.contains("drop table")
            || title_and_args.contains("truncate ")
            || title_and_args.contains("> /dev/sda"));
    if dangerous_command || !edits_file {
        return dangerous_command;
    }

    // The arguments also hold the file's text, where `#!/usr/bin/env`
    // would match, so they only count when no path can be read.
    let path = input
        .and_then(serde_json::Value::as_object)
        .and_then(|args| target_text("edit", args))
        .unwrap_or_else(|| summarize_target("edit", args_preview))
        .to_lowercase();
    if path.is_empty() {
        return title_and_args.contains(".ssh/")
            || SYSTEM_DIRS.iter().any(|dir| title_and_args.contains(dir));
    }
    let mut path = lexical_normalize(Path::new(&path));
    if path.starts_with("..") {
        // The project folder isn't known here, so assume the path climbs to the root.
        path = lexical_normalize(&Path::new("/").join(path));
    }
    path.components().any(|part| part.as_os_str() == ".ssh")
        || SYSTEM_DIRS.iter().any(|dir| path.starts_with(dir))
}

pub const PATH_KEYS: &[&str] = &["path", "file_path", "filePath", "filename"];
pub const CMD_KEYS: &[&str] = &["command", "cmd", "args"];

pub enum ToolTarget<'a> {
    Path(&'a str),
    Command(&'a str),
}

/// Primary target shared by approval and tool summaries.
pub fn tool_target<'a>(
    kind: &str,
    args: &'a serde_json::Map<String, serde_json::Value>,
) -> Option<ToolTarget<'a>> {
    let pick = |keys: &[&str]| keys.iter().find_map(|key| args.get(*key)?.as_str());
    match kind {
        "edit" | "write" | "read" | "delete" | "move" => pick(PATH_KEYS).map(ToolTarget::Path),
        "execute" => pick(CMD_KEYS)
            .and_then(|command| command.lines().next())
            .map(ToolTarget::Command),
        _ => None,
    }
}

/// Whether `summarize_target` names everything the approval covers, so a lock-screen
/// `Allow` stands on the whole request. A bare `read` path does. An `execute` command does
/// when it is one line and carries no other argument that changes what runs, since the
/// summary keeps only its first line and drops display-only keys. An edit's new content and
/// a move's destination are not in the summary at all.
pub fn target_summary_is_complete(kind: &str, args_preview: &str) -> bool {
    let Ok(serde_json::Value::Object(args)) = serde_json::from_str(args_preview) else {
        return false;
    };
    match kind {
        "read" => names_one_target(&args, PATH_KEYS),
        "execute" => names_one_target(&args, CMD_KEYS),
        _ => false,
    }
}

/// Keys an agent adds for the person reading the card. They never change what runs, so
/// their presence does not make the summary partial.
const DISPLAY_ONLY_KEYS: &[&str] = &["description"];

/// The whole request is one entry from `keys`, whose value is a non-empty single-line
/// string, plus any display-only key. A second path, or an argument that changes what runs
/// and the summary drops, would be approved unseen.
fn names_one_target(args: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> bool {
    let mut named = 0;
    for (key, value) in args {
        if DISPLAY_ONLY_KEYS.contains(&key.as_str()) {
            continue;
        }
        named += 1;
        let names_it = keys.contains(&key.as_str())
            && value.as_str().is_some_and(|target| {
                !target.trim().is_empty() && !target.chars().any(hides_display)
            });
        if !names_it {
            return false;
        }
    }
    named == 1
}

/// Characters a lock screen can draw differently from the text that runs: control
/// characters, bidi controls and zero-width marks.
pub fn hides_display(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// Raw path or first command line for the home approval projection.
pub fn summarize_target(kind: &str, args_preview: &str) -> String {
    let Ok(serde_json::Value::Object(args)) = serde_json::from_str(args_preview) else {
        return String::new();
    };
    target_text(kind, &args).unwrap_or_default()
}

fn target_text(kind: &str, args: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    tool_target(kind, args)
        .map(|(ToolTarget::Path(value) | ToolTarget::Command(value))| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_summary_is_complete_only_when_it_names_the_whole_request() {
        let cases = [
            ("read", r#"{"path":"/safe"}"#, true),
            // A second path entry is approved unseen behind the one the body shows.
            ("read", r#"{"path":"/safe","file_path":"/secret"}"#, false),
            ("read", r#"{"path":"  "}"#, false),
            ("read", r#"{"path":"/tmp/a\u007fb"}"#, false),
            // Bidi and zero-width characters can display differently from what runs.
            ("read", r#"{"path":"/tmp/a\u202eb"}"#, false),
            ("read", r#"{"path":"/tmp/a\u2066b"}"#, false),
            ("read", r#"{"path":"/tmp/a\u200bb"}"#, false),
            ("execute", r#"{"command":"ls"}"#, true),
            // Claude's Bash calls carry a description for the reader; it runs nothing.
            (
                "execute",
                r#"{"command":"cargo test","description":"Run tests"}"#,
                true,
            ),
            ("execute", r#"{"description":"Run tests"}"#, false),
            (
                "execute",
                r#"{"command":"ls","args":["/secret"],"description":"list"}"#,
                false,
            ),
            ("execute", r#"{"command":"ls","args":["/secret"]}"#, false),
            ("execute", r#"{"command":"ls\nrm -rf ~"}"#, false),
            (
                "execute",
                r#"{"command":"ls","dangerouslyDisableSandbox":true}"#,
                false,
            ),
            // The body names a path, never the content or the destination.
            ("edit", r#"{"path":"/safe"}"#, false),
            ("move", r#"{"path":"/safe"}"#, false),
            ("execute", "not json", false),
        ];
        for (kind, args, complete) in cases {
            assert_eq!(
                target_summary_is_complete(kind, args),
                complete,
                "{kind} {args}"
            );
        }
    }

    #[test]
    fn choice_list_needs_every_option_to_share_one_kind() {
        let option = |id: &str, kind| ApprovalOption {
            option_id: id.into(),
            name: id.into(),
            kind,
            preview: None,
        };
        let cases = [
            ("empty", vec![], false),
            (
                "single option",
                vec![option("once", ApprovalOptionKind::AllowOnce)],
                false,
            ),
            (
                "permission vocabulary",
                vec![
                    option("once", ApprovalOptionKind::AllowOnce),
                    option("always", ApprovalOptionKind::AllowAlways),
                    option("no", ApprovalOptionKind::RejectOnce),
                ],
                false,
            ),
            (
                "gemini mcp",
                vec![
                    option("proceed_always_server", ApprovalOptionKind::AllowAlways),
                    option("proceed_always_tool", ApprovalOptionKind::AllowAlways),
                    option("proceed_once", ApprovalOptionKind::AllowOnce),
                    option("cancel", ApprovalOptionKind::RejectOnce),
                ],
                false,
            ),
            (
                "pi confirm",
                vec![
                    option("yes", ApprovalOptionKind::AllowOnce),
                    option("no", ApprovalOptionKind::RejectOnce),
                ],
                false,
            ),
            (
                "pi two-option question",
                vec![
                    option("choice-0", ApprovalOptionKind::AllowOnce),
                    option("choice-1", ApprovalOptionKind::AllowOnce),
                ],
                true,
            ),
            (
                "pi four-option question",
                vec![
                    option("choice-0", ApprovalOptionKind::AllowOnce),
                    option("choice-1", ApprovalOptionKind::AllowOnce),
                    option("choice-2", ApprovalOptionKind::AllowOnce),
                    option("choice-3", ApprovalOptionKind::AllowOnce),
                ],
                true,
            ),
        ];
        for (name, options, expected) in cases {
            assert_eq!(is_choice_list(&options), expected, "{name}");
        }
    }

    #[test]
    fn nonce_target_summary_and_legacy_decode() {
        assert!(is_destructive(
            "Bash",
            "execute",
            r#"{"command":"rm -rf /tmp/foo"}"#,
            None
        ));
        assert!(is_destructive(
            "Bash",
            "execute",
            r#"{"command":"git push --force origin main"}"#,
            None
        ));
        assert!(!is_destructive(
            "Bash",
            "execute",
            r#"{"command":"ls -la"}"#,
            None
        ));
        assert!(is_destructive(
            "Write",
            "write",
            r#"{"path":"/etc/hosts"}"#,
            None
        ));
        assert!(!is_destructive(
            "Read",
            "read",
            r#"{"path":"/etc/hosts"}"#,
            None
        ));
        // Claude titles the call with the command, so the shell words reach the check
        // through `execute` rather than through a tool name.
        assert!(is_destructive(
            "rm -rf ~/work",
            "execute",
            r#"{"command":"rm -rf ~/work","description":"Clean up"}"#,
            None
        ));
        assert!(!is_destructive(
            "cargo test",
            "execute",
            r#"{"command":"cargo test","description":"Run tests"}"#,
            None
        ));

        let cases = [
            // kind, args_preview, expected
            ("read", r#"{"path":"src/foo.rs"}"#, "src/foo.rs"),
            ("edit", r#"{"file_path":"a/b.rs"}"#, "a/b.rs"),
            ("write", r#"{"filePath":"c.txt"}"#, "c.txt"),
            // execute keeps only the first command line
            ("execute", "{\"command\":\"ls -la\\nrm x\"}", "ls -la"),
            // unknown kind and non-object args yield no target
            ("think", r#"{"path":"x"}"#, ""),
            ("read", "not json", ""),
            ("read", "{}", ""),
        ];
        for (kind, args, expected) in cases {
            assert_eq!(summarize_target(kind, args), expected, "{kind}/{args}");
        }

        let a = Nonce::new();
        let b = Nonce::new();
        assert_ne!(a, b);
        assert_eq!(a.0.len(), NONCE_BYTES * 2);
        assert!(a.0.chars().all(|c| c.is_ascii_hexdigit()));

        // Event logs written before options existed still decode (#3779).
        let legacy = serde_json::json!({
            "nonce": "abc",
            "tool_call": {
                "id": "tc",
                "name": "Bash",
                "kind": "execute",
                "args_preview": "{}",
                "started_at": "2026-01-01T00:00:00Z",
            },
            "destructive": false,
            "requested_at": "2026-01-01T00:00:00Z",
            "resolved": null,
        });
        let approval: Approval = serde_json::from_value(legacy).expect("legacy approval");
        assert!(approval.options.is_empty());
        assert!(!approval.choice);
    }
}
