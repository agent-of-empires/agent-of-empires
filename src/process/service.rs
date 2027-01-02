//! Shared types for the login service backends.
//!
//! Platform-specific names, unit files and service-manager calls live in
//! `src/process/{macos,linux}.rs`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildNamespace {
    Release,
    Debug,
}

impl BuildNamespace {
    pub fn current() -> Self {
        if cfg!(debug_assertions) {
            Self::Debug
        } else {
            Self::Release
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Debug => "debug",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub trait CommandRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<CommandOutput>;
}

pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<CommandOutput> {
        let output = std::process::Command::new(program)
            .args(args)
            .output()
            .with_context(|| format!("running {program}"))?;
        Ok(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// A failed load, with whether the start request was sent already.
#[derive(Debug)]
pub enum LoadFailure {
    /// Failed before the start request: no job was asked to start.
    BeforeStart(Error),
    /// The start request was sent; the manager may have accepted it.
    StartAttempted(Error),
}

impl LoadFailure {
    pub fn start_attempted(&self) -> bool {
        matches!(self, Self::StartAttempted(_))
    }

    pub fn into_error(self) -> Error {
        match self {
            Self::BeforeStart(error) | Self::StartAttempted(error) => error,
        }
    }
}

impl std::fmt::Display for LoadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BeforeStart(error) | Self::StartAttempted(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for LoadFailure {}

/// Everything a unit file needs, apart from the platform's naming and paths.
pub struct ServiceDefinition {
    pub namespace: BuildNamespace,
    pub profile: String,
    /// Whether the installed name is the default-profile name.
    pub is_default_profile: bool,
    pub binary: PathBuf,
    pub home: PathBuf,
    pub log_path: PathBuf,
    pub path_env: Option<String>,
    pub xdg_config_home: Option<String>,
    /// Whether the manager starts the job automatically at login.
    pub run_at_load: bool,
    /// Whether the configured launch mode runs without the Web dashboard.
    pub core_only: bool,
}

pub trait ServiceBackend {
    fn platform_name(&self) -> &'static str;
    fn name(&self, namespace: BuildNamespace, profile: &str, is_default_profile: bool) -> String;
    fn unit_path(
        &self,
        namespace: BuildNamespace,
        profile: &str,
        is_default_profile: bool,
        home: &Path,
        xdg_config_base: &Path,
    ) -> PathBuf;
    fn render(&self, definition: &ServiceDefinition) -> String;
    fn managed_marker(&self) -> &'static str;
    fn is_managed(&self, contents: &str) -> bool {
        contents
            .lines()
            .any(|line| line.trim() == self.managed_marker())
    }
    /// The app directory a managed definition records, when the platform
    /// definition embeds one. A definition from another app directory cannot
    /// own this installation even though it carries the managed marker.
    fn managed_app_dir(&self, _contents: &str) -> Option<PathBuf> {
        None
    }
    /// Verify any loaded job with this name comes from `unit_path` before
    /// replacing it, unless `adopt` explicitly accepts a different origin.
    fn check_job_origin(&self, name: &str, unit_path: &Path, adopt: bool) -> Result<()>;
    /// Write is already done. Start the job, or restart it when it is already
    /// running, so an applying install always uses the definition on disk.
    fn load(
        &self,
        name: &str,
        unit_path: &Path,
        adopt: bool,
    ) -> std::result::Result<(), LoadFailure>;
    /// Whether a running or pending job for this definition still exists.
    /// Ok(false) only when the manager confirms none; Err when it cannot say.
    fn has_running_or_pending_job(&self, name: &str) -> Result<bool>;
    /// Stop and disable the job after checking its origin. Ok only when the job
    /// is confirmed absent.
    fn stop_and_disable(&self, name: &str, unit_path: &Path, adopt: bool) -> Result<()>;
    fn reload(&self) -> Result<()>;
    fn is_active(&self, name: &str) -> Result<bool>;
    /// Whether the manager still owns the job, whether it is running,
    /// starting, or loaded but stopped. False only when the job is stopped and
    /// no longer owned, which lets a manual Daemon start and stop freely.
    fn job_owned_by_manager(&self, name: &str) -> Result<bool> {
        self.is_active(name)
    }
    /// Whether the manager could still start this definition at login or on its
    /// next action. A fresh install that cannot start must release its
    /// supervision reservation.
    fn scheduled_at_login(&self, name: &str, unit_path: &Path) -> Result<bool>;
}
