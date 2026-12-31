//! `aoe tmux` command implementation

use anyhow::Result;
use clap::{Args, Subcommand};

#[derive(Subcommand)]
pub enum TmuxCommands {
    /// Output session info for use in custom tmux status bar
    ///
    /// Add this to your ~/.tmux.conf:
    ///   set -g status-right "#(aoe tmux status)"
    Status(TmuxStatusArgs),
}

#[derive(Args)]
pub struct TmuxStatusArgs {
    /// Output format (text or json)
    #[arg(short, long, default_value = "text")]
    format: String,
}

#[tracing::instrument(target = "tmux.status", skip_all)]
pub fn run_status(args: TmuxStatusArgs) -> Result<()> {
    use crate::tmux::status_bar::get_session_info_for_current;

    let info = get_session_info_for_current();
    if args.format == "json" {
        println!("{}", serde_json::to_string(&status_json(info.as_ref()))?);
    } else if let Some(info) = info {
        let mut output = format!("aoe: {}", info.title);
        if let Some(b) = &info.branch {
            output.push_str(" | ");
            output.push_str(b);
        }
        if let Some(s) = &info.sandbox {
            output.push_str(" [");
            output.push_str(s);
            output.push(']');
        }
        print!("{}", output);
    }

    Ok(())
}

fn status_json(info: Option<&crate::tmux::status_bar::SessionInfo>) -> serde_json::Value {
    match info {
        Some(info) => serde_json::json!({
            "title": info.title,
            "branch": info.branch,
            "sandbox": info.sandbox,
        }),
        None => serde_json::Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::status_json;
    use crate::tmux::status_bar::SessionInfo;
    use serde_json::json;

    #[test]
    fn status_json_contract() {
        for (info, expected) in [
            (
                Some(SessionInfo {
                    title: "Review session".into(),
                    branch: Some("feature/contracts".into()),
                    sandbox: Some("docker".into()),
                }),
                json!({"title": "Review session", "branch": "feature/contracts", "sandbox": "docker"}),
            ),
            (
                Some(SessionInfo {
                    title: "Local session".into(),
                    branch: None,
                    sandbox: None,
                }),
                json!({"title": "Local session", "branch": null, "sandbox": null}),
            ),
            (None, json!(null)),
        ] {
            assert_eq!(status_json(info.as_ref()), expected);
        }
    }
}
