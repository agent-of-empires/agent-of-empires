use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agent_of_empires::daemon::{local_unix_client, DaemonClient, RenameSessionBody};
use futures_util::{stream::FuturesUnordered, StreamExt};
use serial_test::parallel;
use tokio::io::{self as async_io, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

const DEADLINE: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[parallel]
async fn tui_does_not_replay_rename_after_lost_receipt() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("lost_rename_receipt");
    h.remove_env("AOE_CITYHALL_MODE");
    h.stop_daemon_on_drop();
    h.run_cli_ok(&["serve", "--core-only"]);
    let (original, submitted, fresh) = ("Original fixture", "Unconfirmed rename", "Fresh fixture");
    let id = h.add_session(&[h.project_path().to_str().unwrap(), "-t", original]);
    let sockets = FixtureSockets::redirect(app_dir_in(h.home_path()).join("daemon/api.sock"));
    let daemon = local_unix_client(&sockets.daemon).unwrap();
    let epoch = daemon.runtime_info().await.unwrap().epoch;
    let (cut, control) = mpsc::unbounded_channel();
    let receipt_held = Arc::new(Notify::new());
    let mut relay = JoinSet::new();
    relay.spawn(relay_tui(
        sockets.listen(),
        sockets.daemon.clone(),
        format!("/api/sessions/{id}"),
        control,
        receipt_held.clone(),
    ));

    h.spawn(&["--no-autostart"]);
    h.wait_for_runtime_ready();
    h.wait_for(original);
    h.send_keys("r");
    h.wait_for("Edit Session");
    h.type_text(submitted);
    h.send_keys("Enter");
    timeout(DEADLINE, receipt_held.notified())
        .await
        .expect("the Daemon did not answer the intercepted rename");
    assert_title(&daemon, &epoch, &id, submitted).await;
    assert_eq!(h.read_sessions()[0]["title"], submitted);
    cut.send(()).unwrap();
    h.wait_for("[ r Reconnect ]");

    rename(&daemon, &epoch, &id, fresh).await;
    h.send_keys("n");
    h.assert_screen_contains("[ r Reconnect ]");
    h.assert_screen_not_contains(fresh);
    h.send_keys("r");
    h.wait_for("Resolve Unknown Outcome");
    h.send_keys("Escape");
    h.wait_for(fresh);
    h.assert_screen_not_contains(submitted);

    h.send_keys_unfenced("C-c");
    h.wait_for_exit(DEADLINE);
    drop(cut);
    let requests = timeout(DEADLINE, relay.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(requests, 1, "the TUI sent the fixture PATCH more than once");
    assert_title(&daemon, &epoch, &id, fresh).await;
}

async fn assert_title(daemon: &DaemonClient, epoch: &str, id: &str, title: &str) {
    let snapshot = daemon.runtime_snapshot(epoch).await.unwrap();
    let row = snapshot
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(row.title, title);
}

async fn rename(daemon: &DaemonClient, epoch: &str, id: &str, title: &str) {
    daemon
        .rename_session(
            id,
            &RenameSessionBody {
                title: Some(title.into()),
                group: None,
                profile: None,
                rename_branch: false,
                cli: None,
                remove_container: false,
                leave_container: false,
            },
            epoch,
        )
        .await
        .unwrap();
}

struct FixtureSockets {
    tui: PathBuf,
    daemon: PathBuf,
}

impl FixtureSockets {
    fn redirect(tui: PathBuf) -> Self {
        let daemon = tui.with_file_name("real.sock");
        fs::rename(&tui, &daemon).unwrap();
        Self { tui, daemon }
    }

    fn listen(&self) -> UnixListener {
        let listener = UnixListener::bind(&self.tui).unwrap();
        fs::set_permissions(&self.tui, Permissions::from_mode(0o600)).unwrap();
        listener
    }
}

impl Drop for FixtureSockets {
    fn drop(&mut self) {
        // Put the Daemon's socket back for harness teardown, including on panic.
        let _ = fs::rename(&self.daemon, &self.tui);
    }
}

async fn relay_tui(
    listener: UnixListener,
    daemon: PathBuf,
    rename_path: String,
    mut control: mpsc::UnboundedReceiver<()>,
    receipt_held: Arc<Notify>,
) -> usize {
    let requests = AtomicUsize::new(0);
    let mut links = FuturesUnordered::new();
    loop {
        tokio::select! {
            biased;
            accepted = listener.accept() => {
                let (tui, _) = accepted.unwrap();
                links.push(relay_connection(tui, &daemon, &rename_path, &requests, &receipt_held));
            }
            Some(_) = links.next() => {}
            command = control.recv() => match command {
                Some(()) => links.clear(),
                None => break,
            }
        }
    }
    // The TUI has exited. Drain requests already accepted before reading the count.
    while links.next().await.is_some() {}
    requests.load(Ordering::Relaxed)
}

async fn relay_connection(
    tui: UnixStream,
    daemon: &Path,
    rename_path: &str,
    requests: &AtomicUsize,
    receipt_held: &Notify,
) -> io::Result<()> {
    let mut tui = BufReader::new(tui);
    let mut line = String::new();
    if tui.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let mut fields = line.split_ascii_whitespace();
    let hold = fields.next() == Some("PATCH")
        && fields
            .next()
            .is_some_and(|target| target.ends_with(rename_path))
        && requests.fetch_add(1, Ordering::Relaxed) == 0;
    let mut daemon = UnixStream::connect(daemon).await?;
    daemon.write_all(line.as_bytes()).await?;
    if hold {
        // The first PATCH travels upstream intact. Not one response byte goes back.
        let (mut response, mut request) = daemon.split();
        let withhold = async {
            response.read_u8().await?;
            receipt_held.notify_one();
            std::future::pending::<io::Result<()>>().await
        };
        tokio::select! {
            result = async_io::copy(&mut tui, &mut request) => { result?; }
            result = withhold => { result?; }
        }
    } else {
        async_io::copy_bidirectional(&mut tui, &mut daemon).await?;
    }
    Ok(())
}
