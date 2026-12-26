//! `aoe cityhall` subcommands: produce and consume the CityHall config bundle.

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand, ValueHint};
use reqwest::Method;
use std::path::PathBuf;

use crate::session::cityhall_bundle::{self, CityHallBundle};

#[derive(Subcommand)]
pub enum CityHallCommands {
    /// Write a bundle describing this install's settings and projects
    Export(ExportArgs),

    /// Apply a bundle to this install (merge settings, clone and register
    /// projects, register MCP servers, install plugins and the git identity)
    Apply(ApplyArgs),
}

#[derive(Args)]
pub struct ExportArgs {
    /// Write to a file instead of stdout
    #[arg(long, short, value_hint = ValueHint::FilePath)]
    out: Option<PathBuf>,
}

#[derive(Args)]
pub struct ApplyArgs {
    /// Bundle to apply; `-` reads stdin
    #[arg(value_hint = ValueHint::FilePath)]
    file: String,
}

pub async fn run(command: CityHallCommands) -> Result<()> {
    match command {
        CityHallCommands::Export(args) => run_export(args),
        CityHallCommands::Apply(args) => run_apply(args).await,
    }
}

fn run_export(args: ExportArgs) -> Result<()> {
    let toml = cityhall_bundle::export()?.to_toml()?;
    match args.out {
        Some(path) => {
            std::fs::write(&path, &toml).with_context(|| format!("writing {}", path.display()))?;
            println!("Wrote {}", path.display());
        }
        None => print!("{toml}"),
    }
    Ok(())
}

/// Applying clones repositories, which outlasts the client's default timeout.
const APPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

async fn run_apply(args: ApplyArgs) -> Result<()> {
    let raw = if args.file == "-" {
        std::io::read_to_string(std::io::stdin()).context("reading the bundle from stdin")?
    } else {
        std::fs::read_to_string(&args.file).with_context(|| format!("reading {}", args.file))?
    };

    // Fail on a malformed bundle before starting a Daemon for it.
    CityHallBundle::from_toml(&raw)?;
    let value = super::daemon_client()
        .await?
        .mutate_with(Method::POST, "/api/cityhall/apply", |request| {
            request
                .header(reqwest::header::CONTENT_TYPE, "application/toml")
                .body(raw.clone())
                .timeout(APPLY_TIMEOUT)
        })
        .await
        .map_err(|error| match error {
            crate::acp::client::HttpError::Transport => anyhow::anyhow!(
                "no reply from the Daemon; the apply may still be running there, so check before retrying"
            ),
            error => error.into(),
        })?;
    let report: cityhall_bundle::ApplyReport = serde_json::from_value(value)?;

    println!("Applied {} settings.", report.settings_applied);
    if !report.cloned.is_empty() {
        println!("Cloned: {}", report.cloned.join(", "));
    }
    if !report.registered.is_empty() {
        println!("Registered: {}", report.registered.join(", "));
    }
    if !report.preserved.is_empty() {
        println!("Already in place: {}", report.preserved.join(", "));
    }
    if !report.mcp_servers.is_empty() {
        println!("MCP servers: {}", report.mcp_servers.join(", "));
    }
    if !report.mcp_removed.is_empty() {
        println!("MCP servers removed: {}", report.mcp_removed.join(", "));
    }
    if !report.plugins_installed.is_empty() {
        println!("Plugins installed: {}", report.plugins_installed.join(", "));
    }
    for failure in &report.failures {
        eprintln!("Warning: {failure}");
    }
    if nothing_applied(&report) {
        bail!("nothing could be applied");
    }
    Ok(())
}

fn nothing_applied(report: &cityhall_bundle::ApplyReport) -> bool {
    !report.failures.is_empty()
        && report.settings_applied == 0
        && report.mcp_servers.is_empty()
        && report.mcp_removed.is_empty()
        && report.cloned.is_empty()
        && report.registered.is_empty()
        && report.preserved.is_empty()
        && report.plugins_installed.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_plugin_install_is_not_reported_as_nothing_applied() {
        let report = cityhall_bundle::ApplyReport {
            failures: vec!["plugins: /local/path: must be a gh:owner/repo slug".into()],
            plugins_installed: vec!["acme.widget".into()],
            ..Default::default()
        };
        assert!(!nothing_applied(&report));

        let refused = cityhall_bundle::ApplyReport {
            failures: report.failures,
            ..Default::default()
        };
        assert!(nothing_applied(&refused));
    }
}
