//! The environment an Agent is launched with.

/// The environment the sandboxed launch of `agent` runs with, as far as its authentication
/// goes: `sandbox_env`, then the request's `provider_env`, then the adapter's allowlisted
/// host variables, exactly as the launch claims them. The adapter is the one the supervisor
/// launches ([`crate::acp::AgentRegistry::launched_row`]); a custom `agent_acp_cmd` has none.
pub(crate) fn effective_launch_env(
    agent: &str,
    session: &crate::session::config::SessionConfig,
    sandbox_env: &[crate::containers::EnvEntry],
    request_env: &[(String, String)],
) -> Vec<crate::containers::EnvEntry> {
    effective_launch_env_in(
        &crate::acp::AgentRegistry::with_defaults(),
        agent,
        session,
        sandbox_env,
        request_env,
    )
}

pub(crate) fn effective_launch_env_in(
    registry: &crate::acp::AgentRegistry,
    agent: &str,
    session: &crate::session::config::SessionConfig,
    sandbox_env: &[crate::containers::EnvEntry],
    request_env: &[(String, String)],
) -> Vec<crate::containers::EnvEntry> {
    let spec = registry.launched_row(agent, session).map(|row| &row.spec);
    crate::acp::acp_client::effective_launch_env(sandbox_env, request_env, spec)
}
