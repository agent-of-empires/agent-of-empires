//! The TUI half of first run: it records the welcome answers in the Daemon's setup record,
//! which the dashboard reads too, and hands off to the dashboard when the user picks the
//! browser.

use std::path::Path;

/// What the welcome screen passes to the dashboard when the user picks the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BrowserHandoff {
    pub project_path: String,
}

async fn patch_setup(body: serde_json::Value) -> Result<(), String> {
    let endpoint = crate::acp::client::locate_daemon()
        .await
        .map_err(|e| e.to_string())?;
    crate::acp::client::HttpClient::new(endpoint)
        .map_err(|e| e.to_string())?
        .mutate(reqwest::Method::PATCH, "/api/setup", Some(body))
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Record first-run answers without blocking the UI. A failure is only logged: the
/// local state file already ended first run.
pub(crate) fn report(body: serde_json::Value) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        if let Err(error) = patch_setup(body).await {
            tracing::warn!(target: "tui.first_run", %error, "saving first-run answers failed");
        }
    });
}

/// The setup record's answer for a handoff: the dashboard's first-run New Session form
/// opens in `project_path`, unless that is the home folder, where it keeps its own default.
fn handoff_patch(project_path: &str, home: Option<&Path>) -> serde_json::Value {
    let mut patch = serde_json::json!({ "welcome_seen": true });
    if home != Some(Path::new(project_path)) {
        patch["project_path"] = project_path.into();
    }
    patch
}

/// After the TUI has restored the terminal: save the answers, start the web dashboard on
/// loopback, and open it, where first run opens the New Session form.
pub(crate) async fn hand_off_to_browser(profile: &str, handoff: BrowserHandoff) {
    let patch = handoff_patch(&handoff.project_path, dirs::home_dir().as_deref());
    if let Err(error) = patch_setup(patch).await {
        eprintln!("Couldn't save your first-run answers: {error}");
    }
    // `serve` only replaces a core-only Daemon; it refuses a running dashboard.
    let dashboard_running = tokio::task::spawn_blocking(crate::cli::serve::recorded_launch)
        .await
        .ok()
        .flatten()
        .is_some_and(|launch| !launch.core_only);
    if !dashboard_running {
        println!("Starting the web dashboard…");
        let started = std::env::current_exe().and_then(|exe| {
            let mut command = std::process::Command::new(exe);
            if !profile.is_empty() {
                command.args(["--profile", profile]);
            }
            // The handoff opens the page itself, and the dashboard asks about hooks at
            // launch, so serve neither opens a tab nor prompts.
            command
                .args(["serve", "--no-open"])
                .stdin(std::process::Stdio::null())
                .status()
        });
        match started {
            Ok(status) if status.success() => {}
            Ok(_) => {
                eprintln!("The dashboard did not start. Run `aoe serve` to see why.");
                return;
            }
            Err(error) => {
                eprintln!("Couldn't start the dashboard: {error}. Run `aoe serve`.");
                return;
            }
        }
    }
    let Some(url) = crate::cli::serve::read_serve_urls()
        .into_iter()
        .next()
        .map(|primary| primary.url)
    else {
        eprintln!("The dashboard started, but its address is unknown. Run `aoe serve --status`.");
        return;
    };
    if crate::util::open_url::open_url(&url).is_err() {
        println!("Open this address in your browser:");
    }
    println!();
    println!("  {url}");
    println!();
    println!("Sessions keep running when you close the browser.");
    println!("Run `aoe` any time for the terminal view of the same sessions.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_leaves_the_home_folder_out() {
        let home = Path::new("/home/me");
        for (folder, sent) in [("/home/me", None), ("/home/me/app", Some("/home/me/app"))] {
            let patch = handoff_patch(folder, Some(home));
            assert_eq!(patch["welcome_seen"], true);
            assert_eq!(patch.get("project_path").and_then(|p| p.as_str()), sent);
        }
    }
}
