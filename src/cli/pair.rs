//! `aoe pair` command implementation: one-time codes that add a device.

use std::ffi::OsStr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use reqwest::Method;

use crate::acp::client::http::CodedError;
use crate::acp::client::HttpClient;
use crate::daemon::transport::path_segment;
use crate::daemon::{DeviceCodeStatus, NewDeviceCode};

const CODES: &str = "/api/login/device-codes";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Args)]
pub struct PairArgs {
    #[command(subcommand)]
    pub command: PairCommand,
}

#[derive(Subcommand)]
pub enum PairCommand {
    /// Make a one-time code that adds a device
    Create(CreateArgs),
    /// Show whether a device claimed the code and whether it signed in
    Status(StatusArgs),
    /// Allow the device that claimed the code
    Allow(IdArgs),
    /// End the code and refuse the device that claimed it; an allowed code stays usable
    Close(IdArgs),
}

#[derive(Args)]
pub struct CreateArgs {
    /// Print the code as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct StatusArgs {
    /// The code id that `aoe pair create` printed
    pub id: String,
    /// Print the status as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct IdArgs {
    /// The code id that `aoe pair create` printed
    pub id: String,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[tracing::instrument(target = "cli.pair", skip_all)]
pub async fn run(command: PairCommand) -> Result<()> {
    refuse_remote_daemon(std::env::var_os("AOE_DAEMON_URL").as_deref())?;
    let client = local_client()?;
    match command {
        PairCommand::Create(args) => create(&client, args).await,
        PairCommand::Status(args) => status(&client, args).await,
        PairCommand::Allow(args) => allow(&client, args).await,
        PairCommand::Close(args) => close(&client, args).await,
    }
}

/// Pairing mints and approves device codes for the local Daemon only. An
/// explicit remote selection (`--daemon-url` or `AOE_DAEMON_URL`) must fail
/// before any request is sent to a different Daemon.
fn refuse_remote_daemon(env_url: Option<&OsStr>) -> Result<()> {
    anyhow::ensure!(
        env_url.is_none_or(super::runtime_read::env_url_is_unset),
        "Pairing works only with the local Daemon on this Mac. Remove --daemon-url and AOE_DAEMON_URL, then try again."
    );
    Ok(())
}

fn local_client() -> Result<HttpClient> {
    let socket = crate::daemon::host_transport::local_socket_path()?;
    if !socket.exists() {
        bail!("The local Daemon is not running. Start it with `aoe serve` first.");
    }
    HttpClient::new(crate::daemon::local_unix_endpoint(socket, None))
        .context("Could not reach the local Daemon")
}

async fn call_coded(
    client: &HttpClient,
    method: Method,
    path: &str,
) -> std::result::Result<serde_json::Value, CodedError> {
    client
        .mutate_coded_within(method, path, None, REQUEST_TIMEOUT)
        .await
}

fn coded_error(error: CodedError) -> anyhow::Error {
    match error {
        CodedError::Api { status, text, .. } => {
            let message = server_message(&text)
                .unwrap_or_else(|| format!("The Daemon refused the request (HTTP {status})."));
            anyhow::anyhow!("{message}")
        }
        CodedError::Http(_) => anyhow::anyhow!(
            "Could not reach the local Daemon. Start it with `aoe serve` and try again."
        ),
    }
}

async fn call(client: &HttpClient, method: Method, path: &str) -> Result<serde_json::Value> {
    call_coded(client, method, path).await.map_err(coded_error)
}

fn is_ended(error: &CodedError) -> bool {
    matches!(
        error,
        CodedError::Api {
            code: Some(crate::daemon::ApiErrorCode::DeviceCodeEnded),
            ..
        }
    )
}

fn browser_pairing_refusal(info: &serde_json::Value) -> Option<String> {
    match info.get("browser_pairing").and_then(serde_json::Value::as_bool) {
        Some(true) => None,
        Some(false) => Some(
            "This Daemon cannot serve a browser pairing link because it does not run the Web dashboard. Start a Daemon with the dashboard, or use a build that includes the web feature, then try again.".to_string(),
        ),
        None => {
            let version = info
                .get("app_version")
                .and_then(serde_json::Value::as_str)
                .filter(|version| !version.trim().is_empty())
                .map(|version| format!(" version {version}"))
                .unwrap_or_else(|| " of unknown version".to_string());
            Some(format!(
                "The running Daemon{version} is older than this version of aoe and cannot make a browser pairing link. Restart it with `aoe serve --restart` so it runs this version, then try again."
            ))
        }
    }
}

async fn create(client: &HttpClient, args: CreateArgs) -> Result<()> {
    let info = call(client, Method::GET, "/api/runtime").await?;
    if let Some(refusal) = browser_pairing_refusal(&info) {
        bail!("{refusal}");
    }
    let value = call(client, Method::POST, CODES).await?;
    let made: NewDeviceCode =
        serde_json::from_value(value).context("The Daemon answered with an unexpected code")?;
    if args.json {
        println!("{}", serde_json::to_string(&made)?);
    } else {
        print_create(&made);
    }
    Ok(())
}

fn print_create(made: &NewDeviceCode) {
    print!("{}", create_text(made));
}

fn create_text(made: &NewDeviceCode) -> String {
    format!(
        "Add a device\n\
         ID:      {id}\n\
         Address: {address}\n\
         Code:    {code} (expires in {expires}s)\n\
         Link:    {link}\n\
         Open the link or enter the code on the new device.\n\
         Then check it with `aoe pair status {id}`, allow it with `aoe pair allow {id}`, or end it with `aoe pair close {id}`.\n",
        id = made.id,
        address = made.address,
        code = made.code,
        expires = made.expires_in_secs,
        link = made.link,
    )
}

async fn status(client: &HttpClient, args: StatusArgs) -> Result<()> {
    let id = path_segment(&args.id)?;
    let value = match call_coded(client, Method::GET, &format!("{CODES}/{id}")).await {
        Ok(value) => value,
        Err(error) if args.json && is_ended(&error) => {
            println!(r#"{{"state":"ended"}}"#);
            return Ok(());
        }
        Err(error) => return Err(coded_error(error)),
    };
    let status: DeviceCodeStatus =
        serde_json::from_value(value).context("The Daemon answered with an unexpected status")?;
    if args.json {
        println!("{}", serde_json::to_string(&status)?);
    } else {
        println!("{}", status_text(&args.id, &status));
    }
    Ok(())
}

fn status_text(id: &str, status: &DeviceCodeStatus) -> String {
    match status {
        DeviceCodeStatus::Open { expires_in_secs } => {
            format!("Waiting for a device to scan the code ({expires_in_secs}s left).")
        }
        DeviceCodeStatus::Claimed {
            number,
            user_agent,
            ip,
            expires_in_secs,
        } => format!(
            "Device claimed the code: {user_agent} ({ip}), {expires_in_secs}s left. \
             Confirm the number {number} on both devices, then run `aoe pair allow {id}`."
        ),
        DeviceCodeStatus::Allowed => "Allowed. The device is signing in.".to_string(),
        DeviceCodeStatus::SignedIn => "The new device signed in.".to_string(),
        DeviceCodeStatus::TooManyGuesses => {
            "Too many wrong codes ended it. Create a new code.".to_string()
        }
    }
}

async fn allow(client: &HttpClient, args: IdArgs) -> Result<()> {
    let id = path_segment(&args.id)?;
    let value = call(client, Method::POST, &format!("{CODES}/{id}/allow")).await?;
    if args.json {
        println!("{}", serde_json::to_string(&value)?);
    } else {
        println!("Allowed the new device.");
    }
    Ok(())
}

async fn close(client: &HttpClient, args: IdArgs) -> Result<()> {
    let id = path_segment(&args.id)?;

    // DELETE is idempotent and reports whether an already-approved code was
    // left usable. A code that has already ended (or was removed before its
    // reply arrived) is already closed, so treat DeviceCodeEnded as success.
    let mut value = match call_coded(client, Method::DELETE, &format!("{CODES}/{id}")).await {
        Ok(value) => value,
        Err(error) if is_ended(&error) => serde_json::json!({ "ok": true, "state": "ended" }),
        Err(error) => return Err(coded_error(error)),
    };
    let mut ok = value.get("ok").and_then(serde_json::Value::as_bool) == Some(true);
    let mut state = value
        .get("state")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    if ok && state.is_none() {
        // An older Daemon sends a bare acknowledgement for both a removed code
        // and one it left usable. Ask status before reporting either outcome.
        match call_coded(client, Method::GET, &format!("{CODES}/{id}")).await {
            Ok(status_value) => {
                let status: DeviceCodeStatus = serde_json::from_value(status_value)
                    .context("The Daemon answered with an unexpected status")?;
                match status {
                    DeviceCodeStatus::Allowed => {
                        ok = false;
                        state = Some("allowed".to_string());
                    }
                    DeviceCodeStatus::SignedIn => {
                        ok = false;
                        state = Some("signed_in".to_string());
                    }
                    DeviceCodeStatus::TooManyGuesses => {
                        state = Some("ended".to_string());
                    }
                    DeviceCodeStatus::Open { .. } | DeviceCodeStatus::Claimed { .. } => {
                        bail!(
                            "The Daemon did not confirm that the code closed. It may still be usable. Check it with `aoe pair status {}`.",
                            args.id
                        );
                    }
                }
                value = serde_json::json!({ "ok": ok, "state": state });
            }
            Err(error) if is_ended(&error) => {
                value = serde_json::json!({ "ok": true, "state": "ended" });
                state = Some("ended".to_string());
            }
            Err(error) => return Err(coded_error(error)),
        }
    }
    let closed = ok && state.as_deref() == Some("closed");
    let already_ended = ok && state.as_deref() == Some("ended");

    if ok && !closed && !already_ended {
        bail!(
            "The Daemon did not confirm that the code closed. It may still be usable. Check it with `aoe pair status {}`.",
            args.id
        );
    }
    if args.json {
        println!("{}", serde_json::to_string(&value)?);
    } else {
        println!("{}", close_text(closed, already_ended, state.as_deref()));
    }
    Ok(())
}

fn close_text(closed: bool, already_ended: bool, state: Option<&str>) -> &'static str {
    if already_ended {
        "The code had already ended."
    } else if closed {
        "Closed the code."
    } else if state == Some("signed_in") {
        "The new device already signed in; Close does not sign it out."
    } else {
        "The code was already approved and remains active; Close does not undo an approval."
    }
}

/// The `message` field of a Daemon API error body.
fn server_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let message = value.get("message")?.as_str()?.trim();
    (!message.is_empty()).then(|| message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_text_prints_the_code_id_and_next_commands() {
        let made = NewDeviceCode {
            id: "abc".to_string(),
            code: "BCDF-GHJK".to_string(),
            address: "https://mac.example.ts.net".to_string(),
            link: "https://mac.example.ts.net/login#code=BCDF-GHJK".to_string(),
            qr_svg: None,
            expires_in_secs: 120,
        };
        let text = create_text(&made);
        assert!(text.contains("ID:      abc"), "text:\n{text}");
        assert!(text.contains("aoe pair status abc"));
        assert!(text.contains("aoe pair allow abc"));
        assert!(text.contains("aoe pair close abc"));
        assert!(
            text.contains("Open the link or enter the code"),
            "text:\n{text}"
        );
        assert!(!text.contains("QR"), "text:\n{text}");
    }

    #[test]
    fn remote_daemon_selection_is_refused_before_pairing() {
        let error = refuse_remote_daemon(Some(OsStr::new("https://remote.example"))).unwrap_err();
        assert!(error.to_string().contains("local Daemon"), "{error}");
        refuse_remote_daemon(Some(OsStr::new("  "))).unwrap();
        refuse_remote_daemon(None).unwrap();
    }

    #[test]
    fn pairing_distinguishes_an_older_daemon_from_a_disabled_dashboard() {
        let mut info = serde_json::json!({ "app_version": "1.30.0" });
        let older = browser_pairing_refusal(&info).expect("older daemon refuses safely");
        assert!(older.contains("version 1.30.0"), "{older}");
        assert!(older.contains("aoe serve --restart"), "{older}");
        let unknown = browser_pairing_refusal(&serde_json::json!({})).unwrap();
        assert!(unknown.contains("unknown version"), "{unknown}");
        info["browser_pairing"] = serde_json::json!(false);
        let disabled = browser_pairing_refusal(&info).unwrap();
        assert!(
            disabled.contains("does not run the Web dashboard"),
            "{disabled}"
        );
        info["browser_pairing"] = serde_json::json!(true);
        assert!(browser_pairing_refusal(&info).is_none());
    }

    #[test]
    fn daemon_error_message_is_shown_without_the_json_envelope() {
        let body = r#"{"error":"device_code_unreachable","message":"This dashboard's address only works on this computer."}"#;
        assert_eq!(
            server_message(body).as_deref(),
            Some("This dashboard's address only works on this computer.")
        );
        assert_eq!(server_message("plain"), None);
        assert_eq!(server_message(r#"{"message":"  "}"#), None);
    }

    #[test]
    fn status_text_names_the_number_and_allow_command() {
        let claimed = DeviceCodeStatus::Claimed {
            number: 42,
            user_agent: "aoe · iOS".to_string(),
            ip: "100.64.0.2".to_string(),
            expires_in_secs: 90,
        };
        let text = status_text("abc", &claimed);
        assert!(text.contains("aoe · iOS (100.64.0.2)"));
        assert!(text.contains("number 42"));
        assert!(text.contains("aoe pair allow abc"));
    }

    #[test]
    fn close_text_reports_signed_in_separately_from_pending_approval() {
        let signed_in = close_text(false, false, Some("signed_in"));
        assert!(signed_in.contains("already signed in"));
        assert!(signed_in.contains("does not sign it out"));
        assert!(!signed_in.contains("remains active"));
        let allowed = close_text(false, false, Some("allowed"));
        assert!(allowed.contains("remains active"));
    }
}
