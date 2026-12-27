//! `agent-of-empires group` subcommands implementation

use anyhow::Result;
use clap::{Args, Subcommand};

use crate::cli::daemon_start::require_daemon;
use crate::daemon::{
    ApiErrorCode, CreateGroupBody, DaemonClient, DaemonClientError, DeleteGroupBody,
    DeleteGroupMode, GroupLocation, HideGroupBody, RuntimeHealth, RUNTIME_PROTOCOL_VERSION,
};

#[derive(Subcommand)]
pub enum GroupCommands {
    /// List all groups
    #[command(alias = "ls")]
    List(GroupListArgs),

    /// Create a new group
    Create(GroupCreateArgs),

    /// Delete a group
    Delete(GroupDeleteArgs),

    /// Move session to group
    Move(GroupMoveArgs),

    /// Hide a group: it and every session in it, later ones included, move to the
    /// Hidden section and keep running and taking sends but go quiet
    Hide(GroupHideArgs),

    /// Unhide a group
    Unhide(GroupHideArgs),
}

#[derive(Args)]
pub struct GroupListArgs {
    /// Output as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

impl GroupListArgs {
    pub(crate) fn json(&self) -> bool {
        self.json
    }
}

#[derive(Args)]
pub struct GroupCreateArgs {
    /// Group name
    name: String,

    /// Parent group for creating subgroups
    #[arg(long)]
    parent: Option<String>,
}

#[derive(Args)]
pub struct GroupDeleteArgs {
    /// Group name
    name: String,

    /// Force delete by moving sessions to default group
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
pub struct GroupHideArgs {
    /// Group path
    name: String,
}

#[derive(Args)]
pub struct GroupMoveArgs {
    /// Session ID or title
    identifier: String,

    /// Target group
    group: String,
}

#[tracing::instrument(target = "cli.session", skip_all, fields(profile = %profile))]
pub async fn run(profile: &str, command: GroupCommands) -> Result<()> {
    match command {
        GroupCommands::List(_) => {
            anyhow::bail!("internal error: runtime read reached local dispatch")
        }
        GroupCommands::Create(args) => create_group(profile, args).await,
        GroupCommands::Delete(args) => delete_group(profile, args).await,
        GroupCommands::Move(args) => move_session(profile, args).await,
        GroupCommands::Hide(args) => hide_group(profile, args, true).await,
        GroupCommands::Unhide(args) => hide_group(profile, args, false).await,
    }
}

async fn hide_group(profile: &str, args: GroupHideArgs, hidden: bool) -> Result<()> {
    let name = args.name.trim();
    let (client, epoch) = daemon_client().await?;
    let body = HideGroupBody {
        group: group_location(&client, &epoch, profile, name).await?,
        hidden,
    };
    client.hide_group(&body, &epoch).await?;
    let verb = if hidden { "Hid" } else { "Unhid" };
    println!("✓ {verb} group: {name}");
    Ok(())
}

pub(super) async fn daemon_client() -> Result<(DaemonClient, String)> {
    let client = require_daemon().await?.daemon_client()?;
    let info = client.runtime_info().await?;
    anyhow::ensure!(
        info.protocol_version == RUNTIME_PROTOCOL_VERSION && info.health == RuntimeHealth::Healthy,
        "Daemon runtime is not ready"
    );
    Ok((client, info.epoch))
}

/// The group `path` names in `profile`, or in the connected Daemon's default profile when
/// none is given.
async fn group_location(
    client: &DaemonClient,
    epoch: &str,
    profile: &str,
    path: &str,
) -> Result<GroupLocation> {
    let profile = if profile.is_empty() {
        client
            .runtime_snapshot(epoch)
            .await?
            .contents
            .default_profile
    } else {
        profile.to_string()
    };
    Ok(GroupLocation {
        profile,
        path: path.to_string(),
    })
}

async fn create_group(profile: &str, args: GroupCreateArgs) -> Result<()> {
    let name = args.name.trim();
    let group_path = match args.parent.as_deref().map(str::trim) {
        Some(parent) if !parent.is_empty() => format!("{parent}/{name}"),
        _ => name.to_string(),
    };

    let (client, epoch) = daemon_client().await?;
    client
        .create_group(
            &CreateGroupBody {
                group: group_location(&client, &epoch, profile, &group_path).await?,
                sessions: None,
            },
            &epoch,
        )
        .await?;

    println!("✓ Created group: {}", group_path);
    Ok(())
}

async fn delete_group(profile: &str, args: GroupDeleteArgs) -> Result<()> {
    let name = args.name.trim().to_string();
    let force = args.force;

    let (client, epoch) = daemon_client().await?;
    let body = DeleteGroupBody {
        group: group_location(&client, &epoch, profile, &name).await?,
        mode: if force {
            DeleteGroupMode::KeepSessions
        } else {
            DeleteGroupMode::EmptyOnly
        },
        cleanup: Default::default(),
    };
    let receipt = client.delete_group(&body, &epoch).await.map_err(|e| {
        let not_empty = matches!(
            &e,
            DaemonClientError::Status {
                code: Some(ApiErrorCode::GroupNotEmpty),
                ..
            }
        );
        if !force && not_empty {
            anyhow::Error::from(e).context(format!(
                "Group '{name}' is not empty. Use --force to move its sessions to default group."
            ))
        } else {
            e.into()
        }
    })?;

    println!("✓ Deleted group: {}", name);
    let moved = receipt.outcome.sessions.len();
    if force && moved > 0 {
        println!("  Moved {} sessions to default group", moved);
    }

    Ok(())
}

async fn move_session(profile: &str, args: GroupMoveArgs) -> Result<()> {
    let identifier = args.identifier.trim();
    let group = args.group.trim();
    let (client, info, (id, profile)) = super::session::daemon_row(Some(profile), |rows| {
        let row = super::resolve_session(identifier, rows)?;
        Ok((row.id.clone(), row.profile.clone()))
    })
    .await?;
    let receipt = client
        .move_session_group(
            &id,
            GroupLocation {
                profile,
                path: group.into(),
            },
            identifier.into(),
            &info.epoch,
        )
        .await
        .map_err(|error| {
            if matches!(
                &error,
                DaemonClientError::Status {
                    code: Some(ApiErrorCode::StaleTarget),
                    ..
                }
            ) {
                anyhow::Error::from(error)
                    .context("Session selection changed; no group move was made")
            } else {
                error.into()
            }
        })?;
    let old_group = super::terminal_text(&receipt.outcome.previous_group);

    if old_group.is_empty() {
        println!("✓ Moved session to group: {}", group);
    } else {
        println!("✓ Moved session from '{}' to '{}'", old_group, group);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The local config may name another default than the connected Daemon's.
    #[tokio::test]
    async fn an_omitted_profile_is_the_connected_daemons_default() {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};

        // Capture the daemon client's transport error if this test flakes again.
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_test_writer()
                .with_max_level(tracing::Level::DEBUG)
                .finish(),
        );

        // Serve the mock daemon on a dedicated OS thread. On macOS an accepted
        // socket inherits the listener's nonblocking mode, so restore blocking
        // mode after accept; otherwise a read before the request arrives returns
        // WouldBlock and the mock answers without reading the request.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline
                && shutdown_rx.try_recv() == Err(std::sync::mpsc::TryRecvError::Empty)
            {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buffer = [0u8; 4096];
                        let mut request = Vec::new();
                        loop {
                            match stream.read(&mut buffer) {
                                Ok(0) => break,
                                Ok(read) => {
                                    request.extend_from_slice(&buffer[..read]);
                                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let body = serde_json::json!({
                            "cursor": {"epoch": "e", "revision": 1},
                            "health": {"state": "healthy"},
                            "capabilities": {"mutations": true, "native_interaction": true},
                            "default_profile": "remote",
                            "sessions": [],
                            "profiles": [],
                            "workspace_ordering": [],
                            "global_projects": [],
                        })
                        .to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = DaemonClient::new(&format!("http://{address}"), None).unwrap();

        for (given, expected) in [("", "remote"), ("work", "work")] {
            let group = group_location(&client, "e", given, "team").await.unwrap();
            assert_eq!(
                (group.profile.as_str(), group.path.as_str()),
                (expected, "team")
            );
        }
        let replaced = group_location(&client, "checked earlier", "", "team").await;
        let err = replaced.expect_err("another Daemon's default is not used");
        let is_expected = err.chain().any(|cause| {
            cause
                .downcast_ref::<DaemonClientError>()
                .map_or(false, |error| {
                    matches!(error, DaemonClientError::InvalidMutationReceipt)
                })
        });
        assert!(is_expected, "expected InvalidMutationReceipt, got: {err:?}");

        let _ = shutdown_tx.send(());
        let _ = handle.join();
    }
}
