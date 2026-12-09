//! Confines a `/mcp` caller that holds only its scoped credential to what its `mcp.access`
//! level reaches (see [`super::reach`]).
//!
//! That credential passes the passphrase login on `/mcp`, so a leaked copy must not reach
//! beyond what the session's level names.

use aoe_daemon_client::McpAccess;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use serde_json::Value;

use super::{tool_error, McpServer};
use crate::session::Instance;

/// Tools a scoped caller may use. `suggest_session` is left out: it is not tied to a session.
const SCOPED_TOOLS: [&str; 14] = [
    "whoami",
    "list_sessions",
    "create_session",
    "send",
    "set_mcp_access",
    "request_access",
    "request_link",
    "request_adopt",
    "find_session",
    "send_to_parent",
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

fn id_arg(args: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) => Ok(Some(id.clone())),
        Some(_) => Err(()),
    }
}

fn out_of_scope(message: &str) -> Option<CallToolResult> {
    Some(tool_error("out_of_scope", message))
}

impl McpServer {
    /// Whether a scoped caller may still create at `level` under `parent`, for a create that
    /// waited on its key lock since `scope_refusal` admitted it.
    pub(super) async fn may_create_at(
        &self,
        caller: &str,
        level: McpAccess,
        parent: Option<&str>,
    ) -> bool {
        let reach = self.reach_of(caller).await;
        let instances = self.state.instances.read().await;
        !reach.sandboxed
            && reach.present(&instances)
            && reach.level.covers(level)
            && parent.is_some_and(|parent| reach.may_parent(&instances, parent))
    }

    /// Whether a scoped caller may set `id` to `level` against the state committed now.
    pub(super) async fn may_set_access(&self, caller: &str, id: &str, level: McpAccess) -> bool {
        let reach = self.reach_of(caller).await;
        let instances = self.state.instances.read().await;
        reach.reaches(&instances, id) && !level.is_inherit() && reach.level.covers(level)
    }

    /// The refusal for a scoped `caller`'s `request`, or `None` once the request is confined:
    /// arguments beyond the caller's level are refused, and omitted ones are filled in so the
    /// call stays inside it.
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
        let reach = self.reach_of(caller).await;
        if reach.unresolved && name != "whoami" {
            return out_of_scope(
                "This session's access level could not be resolved, so its aoe tools are unavailable.",
            );
        }
        let instances = self.state.instances.read().await;
        let args = request.arguments.get_or_insert_with(Default::default);
        match name {
            "send" | "read_output" | "wait_for" => {
                return match id_arg(args, "session_id") {
                    Ok(None) => None,
                    Ok(Some(id)) if reach.reaches(&instances, &id) => None,
                    _ => out_of_scope(
                        "`session_id` is outside what this session's access level reaches, whether or not it exists.",
                    ),
                };
            }
            "list_approvals" | "approve" => {
                return match id_arg(args, "session_id") {
                    Ok(None) => None,
                    Ok(Some(id)) if reach.administers(&instances, &id) => None,
                    _ => out_of_scope(
                        "`session_id` must be a session this one may answer approvals for: never itself, and only the sessions it started unless its access level is wider.",
                    ),
                };
            }
            "list_sessions" => {
                let children_of = match id_arg(args, "children_of") {
                    Ok(value) => value,
                    Err(()) => return out_of_scope("`children_of` must be a session id."),
                };
                let own_parent = instances
                    .iter()
                    .find(|i| i.id == caller)
                    .and_then(|i| i.parent_session_id.as_deref());
                return match children_of {
                    Some(id)
                        if own_parent != Some(id.as_str()) && !reach.reaches(&instances, &id) =>
                    {
                        out_of_scope(
                            "`children_of` is outside what this session's access level reaches.",
                        )
                    }
                    _ => None,
                };
            }
            "set_mcp_access" => {
                match id_arg(args, "session_id") {
                    Ok(None) => return None,
                    Ok(Some(id)) if reach.reaches(&instances, &id) => {}
                    _ => {
                        return out_of_scope(
                            "`session_id` is outside what this session's access level reaches, whether or not it exists.",
                        )
                    }
                }
                return match args
                    .get("mcp_access")
                    .map(|value| serde_json::from_value::<McpAccess>(value.clone()))
                {
                    None => None,
                    Some(Ok(level)) if !level.is_inherit() && reach.level.covers(level) => None,
                    _ => out_of_scope(
                        "`mcp_access` must be tree, profile or full, and no wider than the calling session's own level.",
                    ),
                };
            }
            "create_session" => {}
            _ => return None,
        }
        if reach.sandboxed {
            return out_of_scope(
                "A sandboxed session cannot create sessions: a new one could run outside the sandbox.",
            );
        }
        if let Some(Value::String(key)) = args.get("idempotency_key") {
            let foreign = instances.iter().any(|i| {
                i.idempotency_key.as_deref() == Some(key) && !reach.reaches(&instances, &i.id)
            });
            if foreign {
                return out_of_scope(
                    "`idempotency_key` belongs to a session outside what this session's access level reaches.",
                );
            }
        }
        match id_arg(args, "parent_session_id") {
            Ok(Some(id)) if !reach.may_parent(&instances, &id) => {
                return out_of_scope(
                    "`parent_session_id` is outside what this session's access level reaches.",
                );
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                args.insert(
                    "parent_session_id".to_string(),
                    Value::String(caller.to_string()),
                );
            }
            Err(()) => return out_of_scope("`parent_session_id` must be a session id."),
        }
        let requested = match args.get("mcp_access") {
            None | Some(Value::Null) => reach.level,
            Some(value) => match serde_json::from_value::<McpAccess>(value.clone()) {
                Ok(level) if !level.is_inherit() => level,
                _ => return out_of_scope("`mcp_access` must be tree, profile or full."),
            },
        };
        if !reach.level.covers(requested) {
            return out_of_scope("`mcp_access` cannot exceed the calling session's own level.");
        }
        args.insert(
            "mcp_access".to_string(),
            Value::String(requested.as_str().to_string()),
        );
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
