use thiserror::Error;

/// `Display` is single-line: string-carrying variants must be built via `sanitize_stderr`.
#[derive(Debug, Error)]
pub enum DockerError {
    #[error(
        "Docker is not installed or not in PATH. Install: https://docs.docker.com/get-docker/"
    )]
    NotInstalled,

    #[error(
        "Docker daemon is not running. Start Docker Desktop or run: sudo systemctl start docker"
    )]
    DaemonNotRunning,

    #[error("Docker permission denied. On Linux: add your user to the docker group (sudo usermod -aG docker $USER) and re-login")]
    PermissionDenied,

    #[error("Container not found: {0}")]
    ContainerNotFound(String),

    #[error("Container already exists: {0}")]
    ContainerAlreadyExists(String),

    #[error("Image not found: {0}")]
    ImageNotFound(String),

    /// A pull that failed or timed out. `image` and `runtime` alone are safe to show remotely;
    /// `detail` is the runtime's own output.
    #[error("{runtime} couldn't pull image {image}: {detail}")]
    ImagePullFailed {
        runtime: &'static str,
        image: String,
        detail: String,
        reason: super::image_pull::PullFailureReason,
    },

    #[error("Failed to create container: {0}")]
    CreateFailed(String),

    #[error("Failed to start container: {0}")]
    StartFailed(String),

    #[error("Failed to stop container: {0}")]
    StopFailed(String),

    #[error("Failed to remove container: {0}")]
    RemoveFailed(String),

    #[error("Failed to rename container: {0}")]
    RenameFailed(String),

    #[error("Failed to inspect container: {0}")]
    InspectFailed(String),

    /// `reason` names the source and the way out, never a value, a host path or the runtime's
    /// own output: remote clients read it.
    #[error("AoE kept the sandbox container, because it cannot tell what a new one would get for {name}: {reason}")]
    ProviderInputUnknown { name: String, reason: String },

    /// The old container stays. The text says why and the way out, in plain words.
    #[error("{0}")]
    ContainerKept(String),

    /// The old container stays, and a change to the session's folders costs the session that
    /// container. The text says why and what is lost.
    #[error("{0}")]
    ContainerRemovalRequired(String),

    /// [`Self::ContainerKept`] because the runtime cannot keep it next to the new one the
    /// launch needs, whatever the launch needs that for.
    #[error("{0}")]
    CannotReplace(String),

    /// The endpoint a session's container was built on cannot be asked. The text says so in plain
    /// words.
    #[error("{0}")]
    PinnedUnreachable(String),
    /// The pinned endpoint answered, but not with the container's state.
    #[error("{0}")]
    PinnedRefused(String),

    /// A start refused because the session's container is, or may be, on an endpoint AoE no
    /// longer builds on. The text says so in plain words.
    #[error("{0}")]
    PinnedElsewhere(String),

    #[error("Cancelled: {0}")]
    Cancelled(String),

    /// The shared pull this caller was waiting on was cancelled for everyone.
    #[error("The pull of {0} was cancelled")]
    PullCancelled(String),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
}

/// Joins non-blank stderr lines with ` | `; empty input becomes `<no stderr>`.
pub(crate) fn sanitize_stderr(stderr: &str) -> String {
    let joined = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    if joined.is_empty() {
        return "<no stderr>".to_string();
    }
    joined
}

pub type Result<T> = std::result::Result<T, DockerError>;
