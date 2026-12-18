//! Whether a command an agent starts with is installed.

pub(crate) fn find_in_path(binary: &str) -> Option<String> {
    which::which(binary)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// The configured `environment`, whose PATH a spawn also searches for an agent CLI.
pub(crate) fn doctor_environment() -> Vec<(String, String)> {
    crate::session::environment::resolve_host_environment_pairs(
        &crate::session::Config::load_or_warn().environment,
    )
}

pub(crate) fn command_present(command: &str) -> bool {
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
        if crate::acp::adapters::is_bundled(command) {
            return crate::acp::adapters::pinned_launch_block(
                command,
                &doctor_environment(),
                crate::session::Config::load_or_warn()
                    .acp
                    .auto_install_adapters,
            )
            .is_none();
        }
        find_in_path(command).is_some()
    }
}
