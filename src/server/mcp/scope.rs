//! Confines a `/mcp` caller that holds only its scoped credential to its own session tree.
//!
//! That credential passes the passphrase login on `/mcp`, so a leaked copy must not reach
//! beyond the session it belongs to and the sessions that session started.

use rmcp::model::{CallToolRequestParams, CallToolResult};
use serde_json::Value;

use super::{tool_error, McpServer};
use crate::session::Instance;

/// Tools a scoped caller may use. `suggest_session` is left out: it is not tied to a session.
const SCOPED_TOOLS: [&str; 9] = [
    "whoami",
    "list_sessions",
    "create_session",
    "send",
    "send_to_parent",
    "read_output",
    "wait_for",
    "list_approvals",
    "approve",
];

/// Tools whose `session_id` argument names the session they act on.
const SESSION_ID_TOOLS: [&str; 5] = [
    "send",
    "read_output",
    "wait_for",
    "list_approvals",
    "approve",
];

/// Whether `id` is `root` or was started, directly or through other sessions, by `root`.
pub(super) fn in_tree(instances: &[Instance], root: &str, id: &str) -> bool {
    let mut current = id;
    for _ in 0..=instances.len() {
        if current == root {
            return true;
        }
        match instances
            .iter()
            .find(|i| i.id == current)
            .and_then(|i| i.parent_session_id.as_deref())
        {
            Some(parent) => current = parent,
            None => return false,
        }
    }
    false
}

pub(super) fn tool_listed_to_scoped(name: &str) -> bool {
    SCOPED_TOOLS.contains(&name)
}

impl McpServer {
    /// The refusal for a scoped `caller`'s `request`, or `None` once the request is confined:
    /// arguments that would leave the caller's tree are refused, and omitted ones are filled in
    /// so the call stays inside it.
    pub(super) async fn scope_refusal(
        &self,
        caller: &str,
        request: &mut CallToolRequestParams,
    ) -> Option<CallToolResult> {
        let name = request.name.as_ref();
        if !tool_listed_to_scoped(name) {
            return Some(tool_error(
                "out_of_scope",
                format!("`{name}` is not available to a session credential."),
            ));
        }
        let instances = self.state.instances.read().await;
        let args = request.arguments.get_or_insert_with(Default::default);
        let outside = |key: &str, args: &serde_json::Map<String, Value>| match args.get(key) {
            None | Some(Value::Null) => false,
            Some(Value::String(id)) => !in_tree(&instances, caller, id),
            Some(_) => true,
        };
        if SESSION_ID_TOOLS.contains(&name) {
            return outside("session_id", args).then(|| {
                tool_error(
                    "out_of_scope",
                    "`session_id` must be this session or one it started; a session credential reaches no other session, whether or not it exists.",
                )
            });
        }
        if name == "create_session" {
            if instances.iter().any(|i| i.id == caller && i.is_sandboxed()) {
                return Some(tool_error(
                    "out_of_scope",
                    "A sandboxed session cannot create sessions: a new one could run outside the sandbox.",
                ));
            }
            if let Some(Value::String(key)) = args.get("idempotency_key") {
                let foreign = instances.iter().any(|i| {
                    i.idempotency_key.as_deref() == Some(key) && !in_tree(&instances, caller, &i.id)
                });
                if foreign {
                    return Some(tool_error(
                        "out_of_scope",
                        "`idempotency_key` belongs to a session outside this tree.",
                    ));
                }
            }
        }
        let (key, fill) = match name {
            "list_sessions" => ("children_of", true),
            "create_session" => ("parent_session_id", true),
            _ => return None,
        };
        if outside(key, args) {
            return Some(tool_error(
                "out_of_scope",
                format!("`{key}` must be this session or one it started."),
            ));
        }
        if fill && args.get(key).is_none_or(Value::is_null) {
            args.insert(key.to_string(), Value::String(caller.to_string()));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, parent: Option<&str>) -> Instance {
        let mut inst = Instance::new(id, "/repo");
        inst.id = id.to_string();
        inst.parent_session_id = parent.map(str::to_string);
        inst
    }

    #[test]
    fn the_tree_is_the_session_and_everything_it_started() {
        let all = [
            session("root", None),
            session("child", Some("root")),
            session("grandchild", Some("child")),
            session("other", None),
            session("other-child", Some("other")),
        ];
        for (id, expected) in [
            ("root", true),
            ("child", true),
            ("grandchild", true),
            ("other", false),
            ("other-child", false),
            ("missing", false),
        ] {
            assert_eq!(in_tree(&all, "root", id), expected, "{id}");
        }
        assert!(
            !in_tree(&all, "child", "root"),
            "a parent is outside its child's tree"
        );
    }

    #[test]
    fn a_parent_cycle_ends_instead_of_looping() {
        let all = [session("a", Some("b")), session("b", Some("a"))];
        assert!(!in_tree(&all, "root", "a"));
    }
}
