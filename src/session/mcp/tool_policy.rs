//! Which tools of one MCP server a Session may use.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

pub use aoe_daemon_client::{McpToolGroup, McpToolTarget, McpToolToggles};

use super::mcp_toggle::ToggleLayer;

const LAYERS: [ToggleLayer; 4] = [
    ToggleLayer::Session,
    ToggleLayer::Project,
    ToggleLayer::Profile,
    ToggleLayer::Global,
];

/// The group switches never turn this off: a child Session reports to its parent with it.
const GROUP_EXEMPT: (&str, &str) = (crate::plugin::mcp_serve::AOE_SERVER_KEY, "send_to_parent");
/// On even when a layer is unreadable, as a caller of unresolvable reach keeps it.
const WHOAMI: (&str, &str) = (crate::plugin::mcp_serve::AOE_SERVER_KEY, "whoami");

/// The four layers flattened for one server, as the filters need them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerToolPolicy {
    /// Whether a read-only tool that no layer names is on.
    pub read: bool,
    pub write: bool,
    /// Named tools: whether each is on if read-only, and if not.
    pub tools: BTreeMap<String, (bool, bool)>,
    /// A switch layer could not be read, which refusals say.
    #[serde(skip)]
    pub unreadable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolDecision {
    pub enabled: bool,
    pub decided_by: ToggleLayer,
}

/// The closest layer that says anything wins; within a layer the tool beats the server's
/// group, which beats the group of all servers. `layers` is Session first. With `unreadable`
/// only the Session's own switches count and nothing else is on.
pub fn decide(
    key: &str,
    tool: Option<&str>,
    group: Option<McpToolGroup>,
    layers: [&McpToolToggles; 4],
    unreadable: bool,
) -> ToolDecision {
    let group = group.filter(|_| tool.is_none_or(|tool| (key, tool) != GROUP_EXEMPT));
    let exempt = tool.is_some_and(|tool| (key, tool) == GROUP_EXEMPT);
    let count = if unreadable { 1 } else { layers.len() };
    layers
        .into_iter()
        .zip(LAYERS)
        .take(count)
        .find_map(|(toggles, layer)| {
            let server = toggles.servers.get(key);
            tool.and_then(|tool| server?.tools.get(tool).copied())
                .or_else(|| server?.group(group?))
                .or_else(|| toggles.all.get(group?))
                .map(|enabled| ToolDecision {
                    enabled,
                    decided_by: layer,
                })
        })
        .unwrap_or(ToolDecision {
            enabled: !unreadable || exempt || tool.is_some_and(|tool| (key, tool) == WHOAMI),
            decided_by: ToggleLayer::Default,
        })
}

pub fn resolve(key: &str, layers: [&McpToolToggles; 4], unreadable: bool) -> ServerToolPolicy {
    let on = |tool: Option<&str>, group| decide(key, tool, Some(group), layers, unreadable).enabled;
    let named: BTreeSet<&str> = layers
        .iter()
        .filter_map(|toggles| toggles.servers.get(key))
        .flat_map(|server| server.tools.keys().map(String::as_str))
        .chain(
            [GROUP_EXEMPT, WHOAMI]
                .into_iter()
                .filter(|(server, _)| *server == key)
                .map(|(_, tool)| tool),
        )
        .collect();
    let read = on(None, McpToolGroup::Read);
    let write = on(None, McpToolGroup::Write);
    ServerToolPolicy {
        read,
        write,
        tools: named
            .into_iter()
            .filter_map(|tool| {
                let classes = (
                    on(Some(tool), McpToolGroup::Read),
                    on(Some(tool), McpToolGroup::Write),
                );
                // A switch that changes nothing must not restart a Session.
                (classes != (read, write)).then(|| (tool.to_string(), classes))
            })
            .collect(),
        unreadable,
    }
}

impl ServerToolPolicy {
    pub fn unrestricted(&self) -> bool {
        self.read && self.write && self.tools.values().all(|&(read, write)| read && write)
    }

    /// What both policies allow.
    pub fn and(&self, other: &Self) -> Self {
        let tools = self
            .tools
            .keys()
            .chain(other.tools.keys())
            .map(|tool| {
                let (a, b) = (self.classes(tool), other.classes(tool));
                (tool.clone(), (a.0 && b.0, a.1 && b.1))
            })
            .collect();
        Self {
            read: self.read && other.read,
            write: self.write && other.write,
            tools,
            unreadable: self.unreadable || other.unreadable,
        }
    }

    fn classes(&self, tool: &str) -> (bool, bool) {
        self.tools
            .get(tool)
            .copied()
            .unwrap_or((self.read, self.write))
    }

    /// The answer for `tool` when it does not depend on whether the tool is read-only. A caller
    /// that cannot classify the tool refuses it otherwise.
    pub fn settled(&self, tool: &str) -> Option<bool> {
        let (read, write) = self.classes(tool);
        (read == write).then_some(read)
    }

    pub fn allows(&self, tool: &str, read_only: Option<bool>) -> bool {
        let (read, write) = self.classes(tool);
        if read_only == Some(true) {
            read
        } else {
            write
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(json: serde_json::Value) -> McpToolToggles {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn closest_level_wins_then_tool_over_server_group_over_all() {
        let server = |value: serde_json::Value| serde_json::json!({"servers": {"s": value}});
        let off = serde_json::json!({});
        let cases = [
            (
                "closer group beats farther tool",
                server(serde_json::json!({"write": false})),
                server(serde_json::json!({"tools": {"t": true}})),
                false,
            ),
            (
                "tool beats group in one level",
                server(serde_json::json!({"write": false, "tools": {"t": true}})),
                off.clone(),
                true,
            ),
            (
                "server group beats all servers",
                serde_json::json!({"all": {"write": false}, "servers": {"s": {"write": true}}}),
                off.clone(),
                true,
            ),
            (
                "all servers",
                off.clone(),
                serde_json::json!({"all": {"write": false}}),
                false,
            ),
            ("nothing said", off.clone(), off.clone(), true),
        ];
        let empty = McpToolToggles::default();
        for (name, session, global, expected) in cases {
            let (session, global) = (layer(session), layer(global));
            let policy = resolve("s", [&session, &empty, &empty, &global], false);
            assert_eq!(policy.allows("t", None), expected, "{name}");
        }
    }

    #[test]
    fn unreadable_layers_and_send_to_parent() {
        let empty = McpToolToggles::default();
        let session = layer(serde_json::json!({"servers": {"s": {"read": true}}}));
        let global = layer(serde_json::json!({"servers": {"s": {"write": true}}}));
        let policy = resolve("s", [&session, &empty, &empty, &global], true);
        assert!(policy.allows("t", Some(true)));
        assert!(
            !policy.allows("t", Some(false)),
            "unread layers enable nothing"
        );

        let no_write = layer(serde_json::json!({"all": {"write": false}}));
        let policy = resolve("aoe", [&no_write, &empty, &empty, &empty], false);
        assert!(policy.allows("send_to_parent", None));
        assert!(!policy.allows("send", None));
    }

    #[test]
    fn clearing_the_last_switch_prunes_the_server() {
        let mut toggles = McpToolToggles::default();
        let target = McpToolTarget::Tool("t".into());
        toggles.set("s", &target, Some(false));
        toggles.set("s", &target, None);
        assert!(toggles.is_empty());
    }
}
