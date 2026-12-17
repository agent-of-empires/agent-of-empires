//! Where the plugin MCP socket is, on the host and in a sandbox. `server::plugin_mcp_socket`
//! serves it.

/// Where every sandbox container mounts the socket directory, read-only.
pub const CONTAINER_DIR: &str = "/aoe/plugin-mcp";
pub const SOCKET_FILE: &str = "mcp.sock";
pub const FORWARDER_FILE: &str = "forward.mjs";
pub const OAUTH_ROUTE_ARG: &str = "--oauth";
pub const TOKEN_ENV: &str = "AOE_PLUGIN_MCP_TOKEN";
pub const SESSION_ENV: &str = "AOE_PLUGIN_MCP_SESSION";
pub const HEADERS_ENV: &str = "AOE_PLUGIN_MCP_HEADERS";

pub fn container_socket() -> String {
    format!("{CONTAINER_DIR}/{SOCKET_FILE}")
}

pub fn container_forwarder() -> String {
    format!("{CONTAINER_DIR}/{FORWARDER_FILE}")
}

#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(target_os = "linux")]
mod linux {
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use super::CONTAINER_DIR;
    use crate::containers::VolumeMount;

    const DIR_NAME: &str = "plugin-mcp";

    pub(crate) fn host_dir() -> anyhow::Result<PathBuf> {
        Ok(crate::session::get_app_dir()?.join(DIR_NAME))
    }

    /// Opens `dir`, created private to this user if missing, only when it is a real directory
    /// owned by this user that nobody else can write, under the ancestors the daemon socket
    /// directory accepts; later operations go through the handle, so a swapped path cannot
    /// redirect them. Returns the handle with the checked real path: only that path may reach
    /// a container runtime, which would resolve a symlink again at mount time. Never removed:
    /// running containers mount it.
    pub(crate) fn open_dir(dir: &Path) -> std::io::Result<(OwnedFd, PathBuf)> {
        let dir = &real_path(dir)?;
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let refused = |path: &Path, mode: u32, cause: &str, remedy: &str| {
            std::io::Error::other(format!(
                "{} is {cause} (mode {:04o}).\nResolve this by: {remedy}",
                path.display(),
                mode & 0o7777
            ))
        };
        let owner = nix::unistd::geteuid().as_raw();
        for ancestor in dir.ancestors().skip(1) {
            let meta = std::fs::symlink_metadata(ancestor)?;
            if !meta.is_dir()
                || !crate::daemon::host_transport::trusted_ancestor(meta.uid(), meta.mode(), owner)
            {
                return Err(refused(
                    ancestor,
                    meta.mode(),
                    "not a directory only this user or root can write",
                    &format!("chmod go-w {}", ancestor.display()),
                ));
            }
        }
        // O_NOFOLLOW: the path itself must be the directory, not a link to one.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)
            .map_err(|e| {
                std::io::Error::other(format!("{} is not a real directory: {e}", dir.display()))
            })?;
        let meta = file.metadata()?;
        if meta.uid() != owner {
            return Err(refused(
                dir,
                meta.mode(),
                "owned by another user",
                "run as the directory's owner",
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(refused(
                dir,
                meta.mode(),
                "writable by its group or by others",
                &format!("chmod go-w {}", dir.display()),
            ));
        }
        let fd = OwnedFd::from(file);
        let here = anchored(&fd, ".")?;
        if std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))? != *dir {
            return Err(std::io::Error::other(format!(
                "{} changed while it was being checked",
                dir.display()
            )));
        }
        std::fs::set_permissions(here, std::fs::Permissions::from_mode(0o700))?;
        Ok((fd, dir.clone()))
    }

    /// `dir` with every symlink in its parents resolved; the last component stays as named,
    /// so it can never be a link. Symlinks in the user's own configured path
    /// (`/home -> /var/home`, a linked XDG dir) are no attack surface once the real path is
    /// checked and opened through a handle.
    pub(crate) fn real_path(dir: &Path) -> std::io::Result<PathBuf> {
        let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
            return Err(std::io::Error::other(format!(
                "{} has no parent directory",
                dir.display()
            )));
        };
        Ok(std::fs::canonicalize(parent)?.join(name))
    }

    pub(crate) fn anchored(dir: &OwnedFd, child: &str) -> std::io::Result<PathBuf> {
        let base = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        if !base.exists() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        Ok(base.join(child))
    }

    /// The read-only mount every sandbox gets, so a session can use plugin MCP servers no
    /// matter when the daemon starts serving them. Only ensures the directory: any aoe
    /// process builds container configs, and the forwarder belongs to the bound daemon.
    pub(crate) fn sandbox_volume() -> Option<VolumeMount> {
        let prepared = host_dir().and_then(|dir| Ok(open_dir(&dir)?.1));
        match prepared {
            Ok(dir) => Some(VolumeMount {
                host_path: dir.to_string_lossy().into_owned(),
                container_path: CONTAINER_DIR.to_string(),
                read_only: true,
            }),
            Err(error) => {
                tracing::warn!(target: "plugin.mcp", error = %format_args!("{error:#}"),
                    "plugin MCP socket directory unavailable; sandboxes get no plugin MCP mount");
                None
            }
        }
    }
}
