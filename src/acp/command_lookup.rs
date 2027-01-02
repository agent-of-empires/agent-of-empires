//! Whether a command an agent starts with is installed.

use crate::session::Config;

pub fn find_in_path(binary: &str) -> Option<String> {
    which::which(binary)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Why a pinned adapter can't start with `config`, whose `environment` PATH a spawn also
/// searches for an agent CLI.
pub fn pinned_adapter_block(
    adapter: &crate::acp::adapters::AdapterRef,
    config: &Config,
) -> Option<String> {
    crate::acp::adapters::pinned_launch_block(
        adapter,
        &crate::session::environment::resolve_host_environment_pairs(&config.environment),
        None,
        config.acp.auto_install_adapters,
    )
}

/// Whether `command` can be started: an executable regular file on PATH, or at its path.
pub fn command_present(spec: &crate::acp::AgentSpec) -> bool {
    command_present_with(spec, Config::load_or_warn)
}

pub fn command_present_with<C: std::borrow::Borrow<Config>>(
    spec: &crate::acp::AgentSpec,
    config: impl FnOnce() -> C,
) -> bool {
    let command = spec.command.as_str();
    if command.contains("${aoe_data_dir}") {
        return crate::session::get_app_dir()
            .map(|dir| {
                find_in_path(&command.replace("${aoe_data_dir}", &dir.to_string_lossy())).is_some()
            })
            .unwrap_or(false);
    }
    if command.contains("${") {
        false
    } else if command.contains('/') || command.contains('\\') {
        find_in_path(command).is_some()
    } else {
        if let Some(adapter) = spec.adapter_ref() {
            return pinned_adapter_block(&adapter, config().borrow()).is_none();
        }
        find_in_path(command).is_some()
    }
}
