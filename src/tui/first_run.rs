//! The TUI half of first run: it records the welcome answers in the Daemon's setup record,
//! which the web setup reads too, and hands off to the web setup when the user picks the
//! browser.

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

/// Record the welcome's Terminal pick without blocking the UI.
pub(crate) fn report_terminal_pick(project_path: String) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(record_terminal_pick(patch_setup, project_path));
}

/// Save the folder, then finish setup. Separate patches: a refused `finished` (the Daemon
/// sees no agent yet, as with only the bundled adapter) must not drop the folder, and only
/// then does `deferred` end web first run, so a finished setup never reads as left early.
async fn record_terminal_pick<F, Fut>(mut save: F, project_path: String)
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    if let Err(error) = save(serde_json::json!({ "project_path": project_path })).await {
        tracing::warn!(target: "tui.first_run", %error, "saving the first session's folder failed");
    }
    let Err(error) = save(serde_json::json!({ "finished": true })).await else {
        return;
    };
    tracing::info!(target: "tui.first_run", %error, "setup not finished, deferring it");
    if let Err(error) = save(serde_json::json!({ "deferred": true })).await {
        tracing::warn!(target: "tui.first_run", %error, "deferring setup failed");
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

/// The side effects of the browser handoff, so tests can stand in for the Daemon, the
/// `serve` launch, the browser and the terminal.
trait HandoffHost {
    async fn save(&mut self, body: serde_json::Value) -> Result<(), String>;
    async fn dashboard_running(&mut self) -> bool;
    /// Run `aoe` with `args` to completion; `Ok(false)` is a failed exit. A supervisor
    /// marker the TUI inherited is dropped, or `serve` would stay in the foreground.
    fn run_aoe(&mut self, args: &[&str]) -> std::io::Result<bool>;
    fn served_url(&mut self) -> Option<String>;
    fn open(&mut self, url: &str) -> bool;
    fn say(&mut self, line: &str);
    fn warn(&mut self, line: &str);
}

struct Terminal;

impl HandoffHost for Terminal {
    async fn save(&mut self, body: serde_json::Value) -> Result<(), String> {
        patch_setup(body).await
    }

    async fn dashboard_running(&mut self) -> bool {
        tokio::task::spawn_blocking(crate::cli::serve::recorded_launch)
            .await
            .ok()
            .flatten()
            .is_some_and(|launch| !launch.core_only)
    }

    fn run_aoe(&mut self, args: &[&str]) -> std::io::Result<bool> {
        let exe = std::env::current_exe()?;
        let mut command = std::process::Command::new(exe);
        command.args(args);
        command.stdin(std::process::Stdio::null());
        for marker in crate::process::SUPERVISOR_ENV_MARKERS {
            command.env_remove(marker);
        }
        Ok(command.status()?.success())
    }

    /// The address a browser on this machine can open, as `aoe serve` picks it: a
    /// wildcard bind lists LAN addresses first, which refuse plaintext.
    fn served_url(&mut self) -> Option<String> {
        let urls = crate::cli::serve::read_serve_urls();
        crate::cli::serve::loopback_url(&urls).or_else(|| urls.first().map(|u| u.url.clone()))
    }

    fn open(&mut self, url: &str) -> bool {
        crate::util::open_url::open_url(url).is_ok()
    }

    fn say(&mut self, line: &str) {
        println!("{line}");
    }

    fn warn(&mut self, line: &str) {
        eprintln!("{line}");
    }
}

/// After the TUI has restored the terminal: save the answers, start the web dashboard on
/// loopback, and open the web setup on the first-session step.
pub(crate) async fn hand_off_to_browser(profile: &str, handoff: BrowserHandoff) {
    hand_off(&mut Terminal, profile, handoff).await;
}

async fn hand_off(host: &mut impl HandoffHost, profile: &str, handoff: BrowserHandoff) {
    if let Err(error) = host
        .save(serde_json::json!({
            "project_path": handoff.project_path,
            "welcome_seen": true,
        }))
        .await
    {
        host.warn(&format!("Couldn't save your first-run answers: {error}"));
    }
    // `serve` only replaces a core-only Daemon; it refuses a running dashboard.
    if !host.dashboard_running().await {
        host.say("Starting the web dashboard…");
        let mut args = Vec::new();
        if !profile.is_empty() {
            args.extend(["--profile", profile]);
        }
        // The handoff opens the page itself, and the dashboard asks about hooks at launch,
        // so serve neither opens a tab nor prompts.
        args.extend(["serve", "--no-open"]);
        match host.run_aoe(&args) {
            Ok(true) => {}
            Ok(false) => {
                host.warn("The dashboard did not start. Run `aoe serve` to see why.");
                return;
            }
            Err(error) => {
                host.warn(&format!(
                    "Couldn't start the dashboard: {error}. Run `aoe serve`."
                ));
                return;
            }
        }
    }
    let Some(url) = host.served_url().and_then(|primary| setup_url(&primary)) else {
        host.warn("The dashboard started, but its address is unknown. Run `aoe serve --status`.");
        return;
    };
    if !host.open(&url) {
        host.say("Open this address in your browser:");
    }
    host.say("");
    host.say(&format!("  {url}"));
    host.say("");
    host.say("Sessions keep running when you close the browser.");
    host.say("Run `aoe` any time for the terminal view of the same sessions.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_terminal_pick_defers_setup_only_when_finishing_is_refused() {
        use serde_json::json;
        for (refuse_finish, deferred) in [(false, false), (true, true)] {
            let sent = std::cell::RefCell::new(Vec::new());
            let save = |body: serde_json::Value| {
                let refused = refuse_finish && body == json!({ "finished": true });
                sent.borrow_mut().push(body);
                async move {
                    if refused {
                        Err("no agent".to_string())
                    } else {
                        Ok(())
                    }
                }
            };
            record_terminal_pick(save, "/src/app".into()).await;
            let mut expected = vec![
                json!({ "project_path": "/src/app" }),
                json!({ "finished": true }),
            ];
            if deferred {
                expected.push(json!({ "deferred": true }));
            }
            assert_eq!(sent.into_inner(), expected, "refuse_finish={refuse_finish}");
        }
    }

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

    #[derive(Default)]
    struct Fake {
        save_fails: bool,
        running: bool,
        start: Option<std::io::Result<bool>>,
        url: Option<&'static str>,
        open_fails: bool,
        saved: Vec<serde_json::Value>,
        launched: Vec<Vec<String>>,
        opened: Vec<String>,
        said: Vec<String>,
        warned: Vec<String>,
    }

    impl HandoffHost for Fake {
        async fn save(&mut self, body: serde_json::Value) -> Result<(), String> {
            self.saved.push(body);
            if self.save_fails {
                Err("no daemon".into())
            } else {
                Ok(())
            }
        }
        async fn dashboard_running(&mut self) -> bool {
            self.running
        }
        fn run_aoe(&mut self, args: &[&str]) -> std::io::Result<bool> {
            self.launched
                .push(args.iter().map(ToString::to_string).collect());
            self.start.take().unwrap_or(Ok(true))
        }
        fn served_url(&mut self) -> Option<String> {
            self.url.map(String::from)
        }
        fn open(&mut self, url: &str) -> bool {
            self.opened.push(url.to_string());
            !self.open_fails
        }
        fn say(&mut self, line: &str) {
            self.said.push(line.to_string());
        }
        fn warn(&mut self, line: &str) {
            self.warned.push(line.to_string());
        }
    }

    #[tokio::test]
    async fn hand_off_starts_the_dashboard_only_when_needed_and_reports_each_failure() {
        const SERVED: &str = "http://127.0.0.1:8081/?token=abc";
        const SETUP: &str = "http://127.0.0.1:8081/setup?token=abc&step=first_session";
        let serve = |profile: &[&str]| {
            let mut args: Vec<String> = profile.iter().map(ToString::to_string).collect();
            args.extend(["serve".into(), "--no-open".into()]);
            vec![args]
        };
        struct Case {
            name: &'static str,
            profile: &'static str,
            host: Fake,
            launched: Vec<Vec<String>>,
            opened: bool,
            prints_url: bool,
            warning: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "fresh start under a profile",
                profile: "work",
                host: Fake {
                    url: Some(SERVED),
                    ..Default::default()
                },
                launched: serve(&["--profile", "work"]),
                opened: true,
                prints_url: true,
                warning: None,
            },
            Case {
                name: "a dashboard already runs",
                profile: "",
                host: Fake {
                    running: true,
                    url: Some(SERVED),
                    ..Default::default()
                },
                launched: vec![],
                opened: true,
                prints_url: true,
                warning: None,
            },
            Case {
                name: "the answers fail to save",
                profile: "",
                host: Fake {
                    save_fails: true,
                    url: Some(SERVED),
                    ..Default::default()
                },
                launched: serve(&[]),
                opened: true,
                prints_url: true,
                warning: Some("Couldn't save your first-run answers: no daemon"),
            },
            Case {
                name: "serve exits with a failure",
                profile: "",
                host: Fake {
                    start: Some(Ok(false)),
                    url: Some(SERVED),
                    ..Default::default()
                },
                launched: serve(&[]),
                opened: false,
                prints_url: false,
                warning: Some("The dashboard did not start. Run `aoe serve` to see why."),
            },
            Case {
                name: "serve cannot be launched",
                profile: "",
                host: Fake {
                    start: Some(Err(std::io::Error::other("no exe"))),
                    url: Some(SERVED),
                    ..Default::default()
                },
                launched: serve(&[]),
                opened: false,
                prints_url: false,
                warning: Some("Couldn't start the dashboard: no exe. Run `aoe serve`."),
            },
            Case {
                name: "no recorded address",
                profile: "",
                host: Fake::default(),
                launched: serve(&[]),
                opened: false,
                prints_url: false,
                warning: Some(
                    "The dashboard started, but its address is unknown. Run `aoe serve --status`.",
                ),
            },
            Case {
                name: "the browser fails to open",
                profile: "",
                host: Fake {
                    url: Some(SERVED),
                    open_fails: true,
                    ..Default::default()
                },
                launched: serve(&[]),
                opened: true,
                prints_url: true,
                warning: None,
            },
        ];
        for mut case in cases {
            let open_fails = case.host.open_fails;
            hand_off(
                &mut case.host,
                case.profile,
                BrowserHandoff {
                    project_path: "/src/app".into(),
                },
            )
            .await;
            let host = case.host;
            let name = case.name;
            assert_eq!(
                host.saved,
                [serde_json::json!({ "project_path": "/src/app", "welcome_seen": true })],
                "{name}"
            );
            assert_eq!(host.launched, case.launched, "{name}");
            assert_eq!(
                host.opened,
                if case.opened {
                    vec![SETUP.to_string()]
                } else {
                    vec![]
                },
                "{name}"
            );
            assert_eq!(
                host.said.contains(&format!("  {SETUP}")),
                case.prints_url,
                "{name}"
            );
            assert_eq!(
                host.said
                    .contains(&"Open this address in your browser:".to_string()),
                open_fails,
                "{name}"
            );
            assert_eq!(
                host.warned.first().map(String::as_str),
                case.warning,
                "{name}"
            );
            assert!(host.warned.len() <= 1, "{name}: {:?}", host.warned);
        }
    }
}
