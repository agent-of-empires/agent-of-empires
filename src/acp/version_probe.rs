use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::time::Duration;

use semver::Version;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeStatus {
    Missing,
    Version { parsed: Version },
    Unparseable { raw: String },
    Failed { message: String },
    TimedOut,
}

pub fn extract_semver(raw: &str) -> Option<Version> {
    raw.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+'))
        .filter_map(|token| {
            let token = token.trim_start_matches('v');
            token
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
                .then(|| Version::parse(token).ok())
                .flatten()
        })
        .next()
}

pub async fn probe_binary_version(binary: &str) -> ProbeStatus {
    match which::which(binary) {
        Ok(path) => probe_path_version(&path).await,
        Err(_) => ProbeStatus::Missing,
    }
}

/// Whether the probe gets the host's `key`, as every default session does.
fn forwards_env_key(key: &std::ffi::OsStr) -> bool {
    use crate::session::environment::{host_env_key_inherited, HOST_BASE_ENV_KEYS};
    HOST_BASE_ENV_KEYS.iter().any(|name| key == *name) || host_env_key_inherited(key, false)
}

/// Whether a wrapper may look for its copy in the folder `key` names.
fn locates_copy(key: &str) -> bool {
    key == "HOME"
        || key.starts_with("XDG_")
            && ["_HOME", "_DIR", "_DIRS"]
                .iter()
                .any(|suffix| key.ends_with(suffix))
}

/// How the process that builds this starts a tool found on `PATH`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct PathLaunch {
    pub path: Option<String>,
    /// The `PATH` the tool gets, its own directory first. `None` when an entry is relative,
    /// because it then depends on the session's folder.
    pub search_path: Option<String>,
    /// The session gets a variable the version probe doesn't: a plugin's default, or an
    /// exported one on the allowlist or naming its plugin's store.
    pub env_beyond_probe: bool,
    /// The variables that say where a wrapper may find its copy.
    pub locations: BTreeMap<String, String>,
}

/// What the process that builds this runs for the registry's agents. The default, from a
/// Daemon that didn't answer, knows nothing.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct AcpLaunches {
    /// By registry id.
    pub path_tools: HashMap<String, PathLaunch>,
    pub core_pins: CorePins,
}

/// The version of each adapter aoe installs, by binary. Empty with `AOE_ACP_ADAPTERS_DIR`
/// set, because a prebuilt copy may be any version.
pub type CorePins = HashMap<String, Version>;

pub fn core_pins() -> CorePins {
    use super::adapters::{pinned_npm_spec, prebuilt_dir, BUNDLED_ADAPTERS};
    if prebuilt_dir().is_some() {
        return CorePins::new();
    }
    BUNDLED_ADAPTERS
        .iter()
        .filter_map(|adapter| {
            let spec = pinned_npm_spec(adapter.binary)?;
            let version = Version::parse(spec.rsplit_once('@')?.1).ok()?;
            Some((adapter.binary.to_string(), version))
        })
        .collect()
}

impl PathLaunch {
    /// `None` for an adapter aoe installs, which never runs from `PATH`.
    pub fn of(row: &super::resolved_agent::ResolvedAcpAgent) -> Option<Self> {
        use super::acp_client::{allowlisted_env_pairs_for, find_agent_binary};
        let spec = &row.spec;
        if spec.adapter_ref().is_some() {
            return None;
        }
        let plugin_defaults = spec
            .plugin_env
            .as_ref()
            .is_some_and(|env| !env.defaults.is_empty());
        let path = find_agent_binary(&spec.command);
        // A session forwards a plugin agent's own store variable, allowlisted or not.
        let store_exported = row
            .paired_tool
            .as_deref()
            .filter(|tool| {
                let native = crate::session::capture::store::native_name(tool);
                crate::agents::native_definition(native).is_none()
            })
            .and(row.declared_store.as_ref())
            .is_some_and(|store| {
                std::env::var_os(&store.config_dir_env).is_some_and(|value| !value.is_empty())
                    && !forwards_env_key(store.config_dir_env.as_ref())
            });
        Some(Self {
            search_path: path
                .as_deref()
                .map(launch_search_path)
                .filter(|value| std::env::split_paths(value).all(|entry| entry.is_absolute()))
                .and_then(|value| value.into_string().ok()),
            path: path.and_then(|path| path.into_os_string().into_string().ok()),
            env_beyond_probe: plugin_defaults
                || store_exported
                || allowlisted_env_pairs_for(spec.env_allowlist.as_deref())
                    .iter()
                    .any(|(key, _)| !forwards_env_key(key.as_ref())),
            locations: std::env::vars_os()
                .filter_map(|(key, value)| {
                    let key = key.into_string().ok().filter(|key| locates_copy(key))?;
                    Some((key, value.to_string_lossy().into_owned()))
                })
                .collect(),
        })
    }

    /// The file alone can't tell: a wrapper at one path finds its helper through `PATH` or
    /// a folder a variable names.
    pub fn same_lookup(&self, other: &Self) -> bool {
        self.search_path.is_some()
            && (&self.path, &self.search_path, &self.locations)
                == (&other.path, &other.search_path, &other.locations)
    }
}

fn launch_search_path(binary: &std::path::Path) -> std::ffi::OsString {
    let own_dir: Vec<_> = binary.parent().map(Into::into).into_iter().collect();
    super::acp_client::prepend_path_dirs(&std::env::var_os("PATH").unwrap_or_default(), &own_dir)
}

async fn probe_path_version(path: &std::path::Path) -> ProbeStatus {
    let session_env = std::env::vars_os().filter(|(key, _)| forwards_env_key(key));
    let child = tokio::process::Command::new(path)
        .arg("--version")
        .env_clear()
        .envs(session_env)
        .env("PATH", launch_search_path(path))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let child = match child {
        Ok(child) => child,
        Err(e) => {
            return ProbeStatus::Failed {
                message: e.to_string(),
            }
        }
    };
    match tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let raw = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .trim()
            .to_string();
            if !output.status.success() {
                return ProbeStatus::Failed {
                    message: if raw.is_empty() {
                        format!("exited with {}", output.status)
                    } else {
                        raw
                    },
                };
            }
            match extract_semver(&raw) {
                Some(parsed) => ProbeStatus::Version { parsed },
                None => ProbeStatus::Unparseable { raw },
            }
        }
        Ok(Err(e)) => ProbeStatus::Failed {
            message: e.to_string(),
        },
        Err(_) => ProbeStatus::TimedOut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::session::test_support::write_script;

    #[cfg(unix)]
    async fn probe_script(body: &str) -> ProbeStatus {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake-agent");
        write_script(&path, body);
        probe_path_version(&path).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_finds_the_adapters_helper_beside_it_first_as_a_session_does() {
        let dir = tempfile::tempdir().unwrap();
        let (other, adapter) = (dir.path().join("other"), dir.path().join("adapter"));
        for (bin, version) in [(&other, "1.0.0"), (&adapter, "2.0.0")] {
            std::fs::create_dir(bin).unwrap();
            write_script(&bin.join("helper"), &format!("echo {version}"));
        }
        write_script(&adapter.join("fake-agent"), "helper");
        let path = std::env::join_paths([&other, &adapter]).unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("PATH", path)]);
        assert_eq!(
            probe_binary_version("fake-agent").await,
            ProbeStatus::Version {
                parsed: Version::new(2, 0, 0)
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_path_version_reads_stderr_version() {
        let status = probe_script("echo 'fake 1.2.3' >&2").await;
        assert_eq!(
            status,
            ProbeStatus::Version {
                parsed: Version::new(1, 2, 3)
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_path_version_forwards_only_a_default_sessions_env() {
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("AOE_TOKEN", "1.1.1"),
            ("ACME_UNRELATED", "2.2.2"),
            ("LANG", "3.3"),
            ("XDG_DATA_HOME", "3"),
        ]);
        let status = probe_script("echo \"$AOE_TOKEN $ACME_UNRELATED $LANG.$XDG_DATA_HOME\"").await;
        assert_eq!(
            status,
            ProbeStatus::Version {
                parsed: Version::new(3, 3, 3)
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_path_version_times_out_on_a_hung_binary() {
        // `exec` so dropping the child kills the sleep itself.
        let status = probe_script("while :; do :; done").await;
        assert_eq!(status, ProbeStatus::TimedOut);
    }
}
