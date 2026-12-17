//! MCP server configuration: layered resolver, global overrides, drift store, project `.mcp.json`.

pub(crate) mod daemon_endpoint;
pub mod mcp_auth;
pub mod mcp_auth_store;
pub mod mcp_model;
pub mod mcp_overrides;
pub mod mcp_state;
pub mod mcp_toggle;
pub(crate) mod plugin_socket;
pub mod project_mcp;
pub mod session_credential;
