//! Oh My Pi (OMP) persisted capture metadata shape.
//!
//! OMP store routing and launch instrumentation moved to the OMP plugin. The
//! persisted metadata type stays so saved sessions from older releases still
//! deserialize until the migration that removes it lands.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

mod options;

pub use options::{reject_omp_secret_args, OMP_RESUME_STYLE_FLAGS};

/// Shape of the effective OMP session store.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OmpStoreKind {
    /// OMP's normal bucket-per-cwd `sessions/<bucket>/<session>.jsonl` layout.
    Managed,
    /// An explicit flat `--session-dir` / `PI_CODING_AGENT_SESSION_DIR` layout.
    Custom,
}

/// Absolute roots used by one OMP process.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OmpStoreLayout {
    pub sessions: PathBuf,
    /// Managed store retained even when `sessions` is an explicit custom store.
    pub managed_sessions: PathBuf,
    pub terminal_sessions: PathBuf,
    pub kind: OmpStoreKind,
}

/// Stable capture inputs persisted with a tmux session.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OmpCaptureMetadata {
    pub layout: OmpStoreLayout,
    pub launched_at_ms: u64,
    #[serde(default)]
    pub launch_id: String,
    #[serde(default)]
    pub launch_marker: String,
    #[serde(default)]
    pub routing_fingerprint: String,
    #[serde(default)]
    pub container_runtime: Option<crate::session::config::ContainerRuntimeName>,
}
