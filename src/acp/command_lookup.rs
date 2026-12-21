//! Whether a command an agent starts with is installed.

pub fn find_in_path(binary: &str) -> Option<String> {
    which::which(binary)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// The configured `environment`, whose PATH a spawn also searches for an agent CLI.
pub fn doctor_environment() -> Vec<(String, String)> {
    crate::session::environment::resolve_host_environment_pairs(
        &crate::session::Config::load_or_warn().environment,
    )
}

pub fn command_present(spec: &crate::acp::AgentSpec) -> bool {
    let command = spec.command.as_str();
    if command.contains("${aoe_data_dir}") {
        return crate::session::get_app_dir()
            .map(|dir| {
                std::path::Path::new(&command.replace("${aoe_data_dir}", &dir.to_string_lossy()))
                    .exists()
            })
            .unwrap_or(false);
    }
    if command.contains("${") {
        false
    } else if command.contains('/') || command.contains('\\') {
        std::path::Path::new(command).exists()
    } else {
        if let Some(adapter) = spec.adapter_ref() {
            return crate::acp::adapters::pinned_launch_block(
                &adapter,
                &doctor_environment(),
                None,
                crate::session::Config::load_or_warn()
                    .acp
                    .auto_install_adapters,
            )
            .is_none();
        }
        find_in_path(command).is_some()
    }
}
