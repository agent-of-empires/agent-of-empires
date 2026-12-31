//! Acp daemon client.
//!
//! HTTP + WebSocket client for talking to an `aoe serve` daemon. Used
//! by:
//!
//! - The `aoe acp *` CLI verbs (history, status, prompt, approve,
//!   cancel, tail, attach).
//! - The TUI structured view (`src/tui/structured_view/`).
//!
//! Clients share endpoint discovery, bounded HTTP decoding and authenticated
//! WebSocket transport. An explicit `AOE_DAEMON_URL` takes precedence; otherwise
//! discovery selects the live local daemon through its owner-verified Unix socket.
//! [`daemon_manager::locate_daemon`] never spawns; starting a daemon belongs to the CLI.

pub mod autostart;
pub mod daemon_manager;
pub mod discovery;
pub mod http;
pub mod passphrase_session;
pub mod ws;

pub use daemon_manager::{locate_daemon, ManagerError};
pub use discovery::{discover, DiscoveryError};
pub use http::{CodedError, HttpClient, HttpError, PluginCommandView, REPLAY_PAGE_SIZE};
pub use ws::{
    connect as ws_connect, connect_with as ws_connect_with, PreviewOpened, WsHandle, WsMessage,
};
