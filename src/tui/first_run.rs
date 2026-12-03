//! The TUI half of first run: it records the welcome answers in the Daemon's setup record,
//! which the web setup reads too, and hands off to the web setup when the user picks the
//! browser.

use std::path::Path;

/// What the welcome screen passes to the web setup when the user picks the browser.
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
/// local state file already ended first run, and the web setup asks again.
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

/// Write settings the Daemon reads through its settings API, into `profile`'s layer.
async fn patch_settings(profile: &str, patch: serde_json::Value) -> Result<(), String> {
    crate::acp::client::locate_daemon()
        .await
        .map_err(|e| e.to_string())?
        .daemon_client()
        .map_err(|e| e.to_string())?
        .patch_settings(Some(profile), &patch)
        .await
        .map_err(|e| e.to_string())
}

/// Turn on `session.pre_trust_agent_folders` in `profile`, the profile the first session
/// starts in.
pub(crate) fn enable_pre_trust(profile: String) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        let patch = serde_json::json!({ "session": { "pre_trust_agent_folders": true } });
        if let Err(error) = patch_settings(&profile, patch).await {
            tracing::warn!(target: "tui.first_run", %error, "turning on pre-trust failed");
        }
    });
}

/// How the welcome names the directory the first session starts in.
pub(crate) fn project_label(path: &Path) -> String {
    let shown = match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    };
    if path.join(".git").exists() {
        format!("{shown} (git)")
    } else {
        shown
    }
}

/// `url` opened on the web setup's first-session step, keeping the token query. The
/// terminal already answered the earlier steps that matter; the rest stay in the rail.
fn setup_url(url: &str) -> Option<String> {
    let mut parsed = reqwest::Url::parse(url).ok()?;
    parsed.set_path("/setup");
    parsed
        .query_pairs_mut()
        .append_pair("step", "first_session");
    Some(parsed.to_string())
}

/// After the TUI has restored the terminal: save the answers, start the web dashboard on
/// loopback, and open the web setup on the first-session step.
pub(crate) async fn hand_off_to_browser(profile: &str, handoff: BrowserHandoff) {
    if let Err(error) = patch_setup(serde_json::json!({
        "project_path": handoff.project_path,
        "welcome_seen": true,
    }))
    .await
    {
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
            // The handoff opens the setup page itself, and the welcome already asked
            // about hooks, so serve neither opens a tab nor prompts.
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
        .and_then(|primary| setup_url(&primary.url))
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
    fn setup_url_keeps_the_token() {
        for (served, expected) in [
            (
                "http://127.0.0.1:8081/?token=abc",
                Some("http://127.0.0.1:8081/setup?token=abc&step=first_session"),
            ),
            (
                "https://box.tail.ts.net/?token=t",
                Some("https://box.tail.ts.net/setup?token=t&step=first_session"),
            ),
            ("not a url", None),
        ] {
            assert_eq!(setup_url(served).as_deref(), expected, "{served}");
        }
    }
}
