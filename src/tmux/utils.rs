//! tmux utility functions

use super::tmux_no_server_running;
use crate::session::config::{
    resolve_tmux_setting, tmux_setting_writes, Config, TmuxOptionWrite, TmuxSetting,
};
use anyhow::{bail, Result};
use std::sync::OnceLock;

pub(crate) const PANE_ENV_FILE_PREFIX: &str = "aoe-pane-env-";

pub fn strip_ansi(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut result = String::with_capacity(content.len());
    let mut span = 0;
    let mut cursor = 0;
    let mut scan_osc = true;

    while cursor + 1 < bytes.len() {
        if bytes[cursor] != b'\x1b' {
            cursor += 1;
            continue;
        }
        let escape_start = cursor;
        while bytes.get(cursor + 1) == Some(&b'\x1b') {
            cursor += 1;
        }
        let end = match bytes.get(cursor + 1) {
            Some(b'[') => {
                let mut end = cursor + 2;
                while end < bytes.len()
                    && bytes[end] != b'\x1b'
                    && !bytes[end].is_ascii_alphabetic()
                {
                    end += 1;
                }
                // A new ESC cancels the unfinished CSI without being consumed.
                end + usize::from(bytes.get(end).is_some_and(u8::is_ascii_alphabetic))
            }
            Some(b']') if scan_osc => {
                let mut end = cursor + 2;
                while end < bytes.len()
                    && bytes[end] != b'\x07'
                    && !(bytes[end] == b'\x1b' && bytes.get(end + 1) == Some(&b'\\'))
                {
                    end += 1;
                }
                if end == bytes.len() {
                    // Keep an unfinished OSC, but still strip CSI inside it.
                    // No later OSC can terminate, so do not scan this tail again.
                    scan_osc = false;
                    cursor += 2;
                    continue;
                }
                end + if bytes[end] == b'\x07' { 1 } else { 2 }
            }
            _ => {
                cursor += 1;
                continue;
            }
        };
        // Escape markers and terminators are ASCII, hence UTF-8 boundaries.
        result.push_str(&content[span..escape_start]);
        span = end;
        cursor = end;
    }
    result.push_str(&content[span..]);
    result
}

/// Only targets ST-terminated (`\x1b\\`) OSC sequences; BEL-terminated ones
/// must pass through unchanged since downstream parsers handle those correctly.
pub fn strip_osc_st(content: &str) -> String {
    const OSC: &str = "\x1b]";
    const ST: &str = "\x1b\\";

    let mut result = String::with_capacity(content.len());
    let mut remaining = content;

    while let Some(osc_start) = remaining.find(OSC) {
        result.push_str(&remaining[..osc_start]);
        let payload = &remaining[osc_start + OSC.len()..];

        let bel_pos = payload.find('\x07');
        let st_pos = payload.find(ST);

        match (bel_pos, st_pos) {
            (Some(b), Some(s)) if b < s => {
                let end = osc_start + OSC.len() + b + 1;
                result.push_str(&remaining[osc_start..end]);
                remaining = &remaining[end..];
            }
            (_, Some(s)) => {
                remaining = &payload[s + ST.len()..];
            }
            _ => {
                result.push_str(&remaining[osc_start..osc_start + OSC.len()]);
                remaining = &remaining[osc_start + OSC.len()..];
            }
        }
    }
    result.push_str(remaining);
    result
}

pub fn sanitize_session_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(20)
        .collect()
}

fn chain_set_option(args: &mut Vec<String>, flags: &[&str]) {
    args.extend([";".to_owned(), "set-option".to_owned()]);
    args.extend(flags.iter().map(|flag| (*flag).to_owned()));
}

/// Append `; set-option -p -t <target> remain-on-exit on` to an in-flight
/// tmux argument list so that remain-on-exit is set atomically with session
/// creation. Using pane-level (`-p`) avoids bleeding into user-created panes
/// in the same session.
///
/// Note: the `-p` (pane-level) flag requires tmux >= 3.0.
pub fn append_remain_on_exit_args(args: &mut Vec<String>, target: &str) {
    chain_set_option(args, &["-p", "-t", target, "remain-on-exit", "on"]);
}

/// Append `; set-option -t <target> pane-base-index 0` to an in-flight tmux
/// argument list so that pane indices always start at 0 regardless of the
/// user's global config. Pane targets address the first pane as `:^`, which
/// resolves regardless of that base; the pin keeps the chained `^.0..^.{n}`
/// captures addressing every pane without a prior `list-panes` round trip.
/// See #488.
pub fn append_pane_base_index_args(args: &mut Vec<String>, target: &str) {
    chain_set_option(args, &["-t", target, "pane-base-index", "0"]);
}

/// Append `; set-option -t <target> default-shell <shell>` so panes the user
/// later splits off this session use their real shell instead of the shared
/// tmux server's frozen `default-shell` (which a dev build with a sandboxed
/// env can poison; see #2608). The first pane is launched with an explicit
/// login-shell command at create time because a `default-shell` set chained
/// after `new-session` is too late for the already-spawned pane.
pub fn append_default_shell_args(args: &mut Vec<String>, target: &str, shell: &str) {
    chain_set_option(args, &["-t", target, "default-shell", shell]);
}

/// Append every `[tmux]`-driven option write that a brand-new session needs, in
/// one call, so the three create paths (`session.rs`, `terminal_session.rs`,
/// `tool_session.rs`) cannot drift in which managed settings they honor.
///
/// Iterates the whole managed-settings table (`TmuxSetting::ALL`) and emits the
/// writes each resolved action declares, so a new managed option is one table
/// row rather than a helper plus an edit here. `LeaveToUser` writes nothing: a
/// session created this instant has no session-scoped value aoe wrote to clear,
/// so declining to write already leaves the user's own config in charge. A tmux
/// session option outranks a global one, so unconditionally forcing values
/// here is what silently overrode the file the user wrote and made `[tmux]
/// mouse` look like a setting that did nothing (issue #3207).
///
/// The status bar row declares no creation-time writes on purpose: it needs a
/// resolved theme and the session's title, so it is applied after creation by
/// [`crate::tmux::status_bar::apply_all_tmux_options`], which resolves the same
/// table and, unlike creation, actively unsets stale session-scoped values on
/// `LeaveToUser`. Resolving the row here still probes the user's tmux config
/// (`user_has_tmux_config`, an `exists()` check over the user's tmux config
/// paths) and discards the result; that is the cost of iterating the table
/// uniformly.
///
/// `mouse on` is what the web dashboard's two-finger scroll on mobile needs
/// when the underlying agent uses tmux copy-mode for scrollback (the default
/// renderer for Claude Code, and all other agents). Claude Code's fullscreen
/// renderer (`/tui fullscreen`) bypasses tmux copy-mode: it runs on the
/// alternate screen and relies on alternate-scroll turning the wheel into
/// arrow keys (it binds the arrows to scroll), so the option is harmless but
/// unused in that mode.
///
/// `config` must be the profile-merged config for the session being created;
/// see [`crate::session::config::resolve_tmux_setting`].
pub fn append_tmux_setting_args(args: &mut Vec<String>, target: &str, config: &Config) {
    for setting in TmuxSetting::ALL {
        let writes = tmux_setting_writes(setting, resolve_tmux_setting(setting, config));
        append_tmux_setting_writes(args, target, writes);
    }
}

/// Append the writes of one managed setting to an in-flight tmux argument
/// list. Pure over the writes, so the emitted tokens are table-testable.
fn append_tmux_setting_writes(args: &mut Vec<String>, target: &str, writes: &[TmuxOptionWrite]) {
    for write in writes {
        let (scope_flags, option, value, quiet) = match *write {
            TmuxOptionWrite::Session {
                option,
                value,
                quiet,
            } => (&["-t", target][..], option, value, quiet),
            TmuxOptionWrite::Server {
                option,
                value,
                quiet,
            } => (&["-s"][..], option, value, quiet),
            TmuxOptionWrite::Window {
                option,
                value,
                quiet,
            } => (&["-w", "-t", target][..], option, value, quiet),
        };
        chain_set_option(args, if quiet { &["-q"] } else { &[] });
        args.extend(scope_flags.iter().map(|flag| flag.to_string()));
        args.push(option.to_string());
        args.push(value.to_string());
    }
}

/// Append `; set-option -t <target> window-size latest` so the tmux window
/// follows the most recently active client. Required for the primary-client
/// resize model: without this, a user's `~/.tmux.conf` could set
/// `window-size smallest`, which would shrink the window to the smallest
/// attached PTY regardless of which client is primary.
pub fn append_window_size_args(args: &mut Vec<String>, target: &str) {
    chain_set_option(args, &["-t", target, "window-size", "latest"]);
}

pub(crate) fn append_session_setup_args(
    args: &mut Vec<String>,
    target: &str,
    config: &Config,
    default_shell: Option<&str>,
) {
    append_remain_on_exit_args(args, target);
    append_pane_base_index_args(args, target);
    append_window_size_args(args, target);
    if let Some(shell) = default_shell {
        append_default_shell_args(args, target, shell);
    }
    append_tmux_setting_args(args, target, config);
}

/// Outcome of one `#{pane_dead}` probe against a session's agent pane.
///
/// The distinction that matters is `Dead` vs `Missing`: tmux answers a
/// `display-message` against a session it cannot find with exit status 0, an
/// empty stdout, and nothing on stderr, so "the pane is alive and not dead"
/// and "there is no such session" are only separable by looking at whether
/// the format expanded to anything at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneProbe {
    /// `#{pane_dead}` expanded to `0`.
    Alive,
    /// `#{pane_dead}` expanded to `1`: the pane exists and its process exited.
    Dead,
    /// tmux ran and resolved nothing, so the session is gone. Not the same as
    /// `Dead`: a caller that gates on `exists()` first wants this to read as
    /// "not dead", while a caller holding a long-lived handle to the session
    /// wants it to read as "stop".
    ///
    /// `Missing` is the precise "tmux resolved the target to nothing" signal,
    /// and only that: exit 0 with empty stdout (the name did not resolve), or
    /// a non-zero exit carrying the recognized no-server / dead-socket
    /// (ENOENT) markers on stderr. There is no tmux server, so every session
    /// on it is gone too. Classifying those as `Unknown` would be worse, not
    /// safer: nothing ever terminates on `Unknown`, so a vanished server would
    /// leave every poller running against sessions that cannot come back
    /// under that server, which is the leak this variant exists to close.
    ///
    /// Every other empty-stdout failure (EACCES, ENOTSOCK, malformed stderr)
    /// is `Unknown`: folding it into `Missing` stops a poller that has seen
    /// the target alive after two such probes. So does stdout that is neither
    /// `0`, `1`, nor empty.
    ///
    /// `Missing` stays precise because any target tmux can resolve *to a
    /// session* expands the format to a digit, including out-of-range window
    /// and pane indices (`:99.0`, `:^.99`), which it falls back from. Only an
    /// unresolvable session name yields empty stdout, so a user's
    /// `pane-base-index` setting cannot make a live pane read as `Missing`.
    /// (Measured against tmux 3.7c.)
    Missing,
    /// tmux itself could not be run, so the probe says nothing about the pane.
    Unknown,
}

#[cfg(any(test, debug_assertions))]
pub mod owned_probe_test_support {
    #[cfg(test)]
    type Callback = Box<dyn FnMut(&mut std::process::Output)>;
    type RemovalCallback = Box<dyn FnOnce(&crate::session::LegacyToolObservation)>;
    type SharedRemovalCallback = Box<dyn FnOnce(&crate::session::LegacyToolObservation) + Send>;
    static SHARED_BEFORE_REMOVAL: std::sync::Mutex<
        Option<(String, String, SharedRemovalCallback)>,
    > = std::sync::Mutex::new(None);
    thread_local! {
        #[cfg(test)]
        static OBSERVER: std::cell::RefCell<Option<Callback>> = const { std::cell::RefCell::new(None) };
        static BEFORE_REMOVAL: std::cell::RefCell<Option<RemovalCallback>> = const { std::cell::RefCell::new(None) };
    }
    #[cfg(test)]
    pub(crate) struct Observer;
    #[cfg(test)]
    impl Observer {
        pub(crate) fn install(callback: impl FnMut(&mut std::process::Output) + 'static) -> Self {
            OBSERVER.with(|slot| {
                assert!(slot.borrow().is_none());
                *slot.borrow_mut() = Some(Box::new(callback));
            });
            Self
        }
    }
    #[cfg(test)]
    impl Drop for Observer {
        fn drop(&mut self) {
            OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    #[cfg(test)]
    pub(crate) struct BeforeRemoval;
    #[cfg(test)]
    impl BeforeRemoval {
        pub(crate) fn install(
            callback: impl FnOnce(&crate::session::LegacyToolObservation) + 'static,
        ) -> Self {
            BEFORE_REMOVAL.with(|slot| {
                assert!(slot.borrow().is_none());
                *slot.borrow_mut() = Some(Box::new(callback));
            });
            Self
        }
    }
    #[cfg(test)]
    impl Drop for BeforeRemoval {
        fn drop(&mut self) {
            BEFORE_REMOVAL.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    pub struct SharedBeforeRemoval;
    impl SharedBeforeRemoval {
        pub fn install(
            socket: String,
            pane: String,
            callback: impl FnOnce(&crate::session::LegacyToolObservation) + Send + 'static,
        ) -> Self {
            let mut slot = SHARED_BEFORE_REMOVAL.lock().unwrap();
            assert!(slot.is_none());
            *slot = Some((socket, pane, Box::new(callback)));
            Self
        }
    }
    impl Drop for SharedBeforeRemoval {
        fn drop(&mut self) {
            SHARED_BEFORE_REMOVAL.lock().unwrap().take();
        }
    }
    pub(super) fn before_removal(expected: &crate::session::LegacyToolObservation) {
        let callback = BEFORE_REMOVAL.with(|slot| slot.borrow_mut().take());
        if let Some(callback) = callback {
            callback(expected);
        }
        let callback = {
            let mut slot = SHARED_BEFORE_REMOVAL.lock().unwrap();
            if slot.as_ref().is_some_and(|(socket, pane, _)| {
                socket == &expected.server.socket && pane == &expected.identity.pane_id
            }) {
                slot.take().map(|(_, _, callback)| callback)
            } else {
                None
            }
        };
        if let Some(callback) = callback {
            callback(expected);
        }
    }
    #[cfg(test)]
    pub(super) fn observe(output: &mut std::process::Output) {
        OBSERVER.with(|slot| {
            if let Some(callback) = slot.borrow_mut().as_mut() {
                callback(output);
            }
        });
    }
}

/// A complete physical census used only to refuse an unrecorded birth.
/// This is not a birth receipt and cannot authorize adoption or cleanup.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PaneBirthInventory {
    socket: String,
    server: Option<crate::session::TmuxServerIdentity>,
    panes: Vec<InventoriedPane>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct InventoriedPane {
    identity: crate::session::LegacyToolIdentity,
    birth: Option<crate::process::ProcessBirthIdentity>,
}

impl PaneBirthInventory {
    pub fn socket(&self) -> &str {
        &self.socket
    }

    pub fn receipt_present(&self, receipt: &crate::session::LegacyToolObservation) -> Result<bool> {
        if self.server.as_ref() == Some(receipt.server.as_ref()) {
            return Ok(self
                .panes
                .iter()
                .any(|pane| pane.identity.pane_id == receipt.identity.pane_id));
        }
        anyhow::ensure!(
            !crate::process::process_birth_is_live(receipt.server.pid, &receipt.server.birth,)?,
            "cannot prove the original terminal handoff server absent"
        );
        Ok(false)
    }

    pub fn ensure_only_preexisting_panes(&self, prior: &Self) -> Result<()> {
        anyhow::ensure!(
            self.socket == prior.socket,
            "terminal handoff socket changed"
        );
        if self.panes.is_empty() {
            if let Some(server) = &prior.server {
                anyhow::ensure!(!crate::process::process_birth_is_live(server.pid, &server.birth)?,
                    "original terminal handoff server remains live but its inventory is unavailable");
            }
            return Ok(());
        }
        anyhow::ensure!(
            self.server == prior.server,
            "terminal handoff server changed; cannot prove an unrecorded birth absent"
        );
        for pane in &self.panes {
            let old = prior
                .panes
                .binary_search_by(|old| old.identity.pane_id.cmp(&pane.identity.pane_id))
                .ok()
                .map(|index| &prior.panes[index]);
            // Capture represents a proven dead pane with None; live panes require a birth.
            anyhow::ensure!(old.is_some_and(|old|
                old.identity.pane_pid == pane.identity.pane_pid && old.birth == pane.birth),
                "unrecorded terminal birth may still exist; close its exact pane explicitly in tmux before selecting a target");
        }
        Ok(())
    }
}

fn parse_pane_birth_inventory_row(
    line: &str,
) -> Result<(u32, crate::session::LegacyToolIdentity, bool)> {
    let mut parts = line.split('|');
    let fields: [Option<&str>; 5] = std::array::from_fn(|_| parts.next());
    let [Some(server_pid), Some(session_id), Some(pane_id), Some(pane_pid), Some(dead)] = fields
    else {
        bail!("malformed complete terminal handoff inventory")
    };
    anyhow::ensure!(
        parts.next().is_none(),
        "extra terminal handoff inventory fields"
    );
    let identity = crate::session::LegacyToolIdentity {
        session_id: session_id.to_owned(),
        pane_id: pane_id.to_owned(),
        pane_pid: if pane_pid.is_empty() {
            None
        } else {
            Some(pane_pid.parse()?)
        },
    };
    anyhow::ensure!(
        crate::tmux::ToolSession::valid_identity(&identity)
            || (dead == "1"
                && identity.pane_pid.is_none()
                && crate::tmux::ToolSession::valid_pane_ids(
                    &identity.session_id,
                    &identity.pane_id,
                )),
        "invalid complete terminal handoff identity"
    );
    let dead = match dead {
        "1" => true,
        "0" => false,
        _ => bail!("invalid complete terminal handoff pane state"),
    };
    Ok((server_pid.parse()?, identity, dead))
}

/// No name, kind, pane-index or first-window filtering is permitted here.
pub fn capture_pane_birth_inventory(
    socket: Option<&str>,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Result<PaneBirthInventory> {
    let socket = match socket {
        Some(socket) => socket.to_owned(),
        None => crate::tmux::native_socket_locator()
            .and_then(|path| path.into_os_string().into_string().ok())
            .ok_or_else(|| anyhow::anyhow!("terminal handoff socket is unavailable"))?,
    };
    let mut command = crate::tmux::tmux_query_command_for_socket(&socket);
    command.args([
        "list-panes",
        "-a",
        "-F",
        "#{pid}|#{session_id}|#{pane_id}|#{pane_pid}|#{pane_dead}",
    ]);
    let output = deadline.run(&mut command)?;
    let mut inventory = PaneBirthInventory {
        socket,
        server: None,
        panes: Vec::new(),
    };
    if !output.status.success() {
        if crate::tmux::tmux_no_server_running(&output.stderr) {
            return Ok(inventory);
        }
        let no_target = std::str::from_utf8(&output.stderr)?.trim() == "no current target";
        anyhow::ensure!(no_target, "complete terminal handoff inventory failed");
        let mut command = crate::tmux::tmux_query_command_for_socket(&inventory.socket);
        command.args(["list-sessions", "-F", "#{session_id}"]);
        let empty = deadline.run(&mut command)?;
        anyhow::ensure!(
            empty.status.success() && empty.stdout.is_empty(),
            "complete terminal handoff inventory is unavailable"
        );
        return Ok(inventory);
    }
    for line in std::str::from_utf8(&output.stdout)?.lines() {
        let (pid, identity, dead) = parse_pane_birth_inventory_row(line)?;
        if let Some(expected) = &inventory.server {
            anyhow::ensure!(
                expected.pid == pid,
                "terminal handoff inventory server changed"
            );
        } else {
            let birth = crate::process::process_birth_identity(pid)?
                .ok_or_else(|| anyhow::anyhow!("terminal handoff server birth unavailable"))?;
            inventory.server = Some(crate::session::TmuxServerIdentity {
                socket: inventory.socket.clone(),
                pid,
                birth,
            });
        }
        let birth = if dead {
            None
        } else {
            Some(
                crate::process::process_birth_identity(
                    identity
                        .pane_pid
                        .ok_or_else(|| anyhow::anyhow!("live pane PID unavailable"))?,
                )?
                .ok_or_else(|| anyhow::anyhow!("live pane birth unavailable"))?,
            )
        };
        inventory.panes.push(InventoriedPane { identity, birth });
    }
    if let Some(server) = &inventory.server {
        anyhow::ensure!(
            crate::process::process_birth_is_live(server.pid, &server.birth)?,
            "terminal handoff server changed during complete inventory"
        );
    }
    inventory
        .panes
        .sort_unstable_by(|left, right| left.identity.pane_id.cmp(&right.identity.pane_id));
    Ok(inventory)
}

/// Identity printed by `new-session`, not a later name-based lookup.
pub(crate) fn created_pane_observation(
    stdout: &[u8],
) -> Result<crate::session::LegacyToolObservation> {
    let text = std::str::from_utf8(stdout)?;
    let mut parts = text.trim_end_matches(['\r', '\n']).splitn(5, '|');
    let fields: [Option<&str>; 5] = std::array::from_fn(|_| parts.next());
    let [Some(session_id), Some(pane_id), Some(pane_pid), Some(server_pid), Some(socket)] = fields
    else {
        bail!("malformed created pane identity");
    };
    let identity = crate::session::LegacyToolIdentity {
        session_id: session_id.to_owned(),
        pane_id: pane_id.to_owned(),
        pane_pid: Some(pane_pid.parse()?),
    };
    anyhow::ensure!(
        crate::tmux::ToolSession::valid_identity(&identity) && !socket.is_empty(),
        "invalid created pane identity"
    );
    let pid = server_pid.parse()?;
    let birth = crate::process::process_birth_identity(pid)?
        .ok_or_else(|| anyhow::anyhow!("created pane server birth unavailable"))?;
    Ok(crate::session::LegacyToolObservation {
        identity,
        server: std::sync::Arc::new(crate::session::TmuxServerIdentity {
            socket: socket.to_owned(),
            pid,
            birth,
        }),
    })
}

pub(crate) struct OwnedPaneProbe {
    pub(crate) state: PaneProbe,
    pub(crate) shell: bool,
    pub(crate) exclusive: bool,
}

/// Capture the physical first pane without turning failed inspection into absence.
pub fn observe_pane(
    session_name: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Result<Option<(crate::session::LegacyToolObservation, PaneProbe, bool)>> {
    let panes = match first_window_pane_ids_classified(session_name, deadline, None) {
        PaneListLookup::Missing => return Ok(None),
        PaneListLookup::Unknown(error) => return Err(error),
        PaneListLookup::Panes(panes) => panes,
    };
    let pane = panes
        .first()
        .ok_or_else(|| anyhow::anyhow!("pane identity unavailable"))?;
    observe_pane_target(
        crate::tmux::tmux_query_command(),
        session_name,
        pane,
        deadline,
    )
    .map(Some)
}

pub fn observe_input_pane(
    session_name: &str,
    pane: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Result<crate::session::LegacyToolObservation> {
    let (first, state, _) =
        observe_pane(session_name, deadline)?.ok_or(crate::tmux::InputTargetChanged)?;
    if pane == first.identity.pane_id {
        anyhow::ensure!(state == PaneProbe::Alive, crate::tmux::InputTargetChanged);
        return Ok(first);
    }
    let selected = observe_pane_target(
        crate::tmux::tmux_query_command_for_socket(&first.server.socket),
        session_name,
        pane,
        deadline,
    );
    let (selected, state, _) = match selected {
        Err(error) if !error.is::<crate::tmux::InputTargetChanged>() => {
            let mut list = crate::tmux::tmux_query_command_for_socket(&first.server.socket);
            list.args([
                "list-panes",
                "-s",
                "-t",
                &first.identity.session_id,
                "-F",
                "#{pane_id}",
            ]);
            if let Ok(output) = deadline.run(&mut list) {
                if output.status.success() {
                    let ids = String::from_utf8_lossy(&output.stdout);
                    let valid_id = |id: &str| {
                        id.strip_prefix('%').is_some_and(|suffix| {
                            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
                        })
                    };
                    if !ids.is_empty()
                        && ids.lines().all(valid_id)
                        && !ids.lines().any(|id| id == pane)
                    {
                        return Err(crate::tmux::InputTargetChanged.into());
                    }
                }
            }
            return Err(error);
        }
        other => other?,
    };
    anyhow::ensure!(
        state == PaneProbe::Alive
            && selected.identity.session_id == first.identity.session_id
            && selected.server == first.server,
        crate::tmux::InputTargetChanged
    );
    Ok(selected)
}

const PHYSICAL_PANE_FORMAT: &str = "#{n:socket_path}|#{socket_path}|#{session_name}|#{session_id}|#{pane_id}|#{pane_pid}|#{pid}|#{pane_dead}|#{pane_current_command}|#{pane_start_command}";

fn observe_pane_target(
    mut command: std::process::Command,
    session_name: &str,
    pane: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Result<(crate::session::LegacyToolObservation, PaneProbe, bool)> {
    // A display-message probe would run after-display-message before hook admission.
    anyhow::ensure!(is_pane_id(pane), crate::tmux::InputTargetChanged);
    command.args([
        "list-panes",
        "-s",
        "-t",
        &format!("={session_name}:"),
        "-F",
        &format!("#{{?#{{==:#{{pane_id}},{pane}}},{PHYSICAL_PANE_FORMAT},}}"),
    ]);
    let output = deadline.run(&mut command)?;
    anyhow::ensure!(output.status.success(), "physical pane inspection failed");
    let (observed, state, command, protected) = parse_physical_pane(
        std::str::from_utf8(&output.stdout)?.trim_start_matches(['\r', '\n']),
        session_name,
        Some(pane),
    )?;
    Ok((
        observed,
        state,
        is_pane_running_shell_command(command, protected),
    ))
}

fn parse_physical_pane<'a>(
    stdout: &'a str,
    session_name: &str,
    pane: Option<&str>,
) -> Result<(
    crate::session::LegacyToolObservation,
    PaneProbe,
    &'a str,
    bool,
)> {
    let (length, data) = stdout
        .trim_end_matches(['\r', '\n'])
        .split_once('|')
        .ok_or_else(|| anyhow::anyhow!("missing tmux socket length"))?;
    let length = length.parse::<usize>()?;
    let socket = data
        .get(..length)
        .ok_or_else(|| anyhow::anyhow!("invalid tmux socket length"))?;
    let suffix = data
        .get(length..)
        .and_then(|rest| rest.strip_prefix('|'))
        .ok_or_else(|| anyhow::anyhow!("malformed tmux socket field"))?;
    let mut parts = suffix.splitn(8, '|');
    let fields: [Option<&str>; 8] = std::array::from_fn(|_| parts.next());
    let [Some(observed_name), Some(session_id), Some(pane_id), Some(pane_pid), Some(server_pid), Some(dead), Some(current_command), Some(start_command)] =
        fields
    else {
        bail!("malformed physical pane observation");
    };
    for (id, prefix) in [(session_id, '$'), (pane_id, '%')] {
        anyhow::ensure!(
            id.strip_prefix(prefix).is_some_and(
                |digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            ),
            "invalid physical pane identity"
        );
    }
    anyhow::ensure!(!socket.is_empty(), "physical tmux socket unavailable");
    anyhow::ensure!(
        observed_name == session_name && pane.is_none_or(|pane| pane_id == pane),
        crate::tmux::InputTargetChanged
    );
    let state = classify_pane_probe(true, dead, &[]);
    anyhow::ensure!(
        state == PaneProbe::Dead || (state == PaneProbe::Alive && !current_command.is_empty()),
        "physical pane state unavailable"
    );
    let pid: u32 = server_pid.parse()?;
    let birth = crate::process::process_birth_identity(pid)?
        .ok_or_else(|| anyhow::anyhow!("physical tmux server birth unavailable"))?;
    let pane_pid = if pane_pid.is_empty() {
        None
    } else {
        Some(pane_pid.parse()?)
    };
    anyhow::ensure!(
        state == PaneProbe::Dead || pane_pid.is_some(),
        "live pane process identity unavailable"
    );
    let observation = crate::session::LegacyToolObservation {
        identity: crate::session::LegacyToolIdentity {
            session_id: session_id.to_owned(),
            pane_id: pane_id.to_owned(),
            pane_pid,
        },
        server: std::sync::Arc::new(crate::session::TmuxServerIdentity {
            socket: socket.to_owned(),
            pid,
            birth,
        }),
    };
    Ok((
        observation,
        state,
        current_command,
        start_command.contains(PANE_ENV_FILE_PREFIX),
    ))
}

/// Fresh observation of the pane this launch created. None means ownership changed.
pub(crate) fn probe_owned_pane(
    session_name: &str,
    expected: &crate::session::LegacyToolObservation,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Result<Option<OwnedPaneProbe>> {
    anyhow::ensure!(
        crate::process::process_birth_is_live(expected.server.pid, &expected.server.birth)?,
        "original tmux server is unavailable"
    );
    let ids = match first_window_pane_ids_classified(
        session_name,
        deadline,
        Some(&expected.server.socket),
    ) {
        PaneListLookup::Panes(ids) => ids,
        PaneListLookup::Unknown(error) => return Err(error),
        PaneListLookup::Missing => {
            let mut command = crate::tmux::tmux_query_command_for_socket(&expected.server.socket);
            command.args([
                "list-panes",
                "-a",
                "-F",
                "#{pid}|#{session_id}|#{pane_id}|#{socket_path}",
            ]);
            let output = deadline.run(&mut command)?;
            anyhow::ensure!(
                output.status.success(),
                "tmux absence inventory failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = std::str::from_utf8(&output.stdout)?;
            anyhow::ensure!(
                !stdout.trim().is_empty(),
                "tmux absence inventory omitted server identity"
            );
            let mut owned_identity_present = false;
            for line in stdout.lines() {
                let mut parts = line.splitn(4, '|');
                let fields: [Option<&str>; 4] = std::array::from_fn(|_| parts.next());
                let [Some(server_pid), Some(session_id), Some(pane_id), Some(socket)] = fields
                else {
                    bail!("malformed tmux absence inventory");
                };
                anyhow::ensure!(
                    socket == expected.server.socket
                        && server_pid.parse::<u32>()? == expected.server.pid,
                    "tmux absence inventory came from a different server"
                );
                for (id, prefix) in [(session_id, '$'), (pane_id, '%')] {
                    anyhow::ensure!(
                        id.strip_prefix(prefix).is_some_and(|digits| {
                            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                        }),
                        "malformed tmux absence inventory identity"
                    );
                }
                owned_identity_present |= session_id == expected.identity.session_id
                    || pane_id == expected.identity.pane_id;
            }
            anyhow::ensure!(
                crate::process::process_birth_is_live(expected.server.pid, &expected.server.birth)?,
                "original tmux server changed during absence inventory"
            );
            if owned_identity_present {
                return Ok(None);
            }
            return Ok(Some(OwnedPaneProbe {
                state: PaneProbe::Missing,
                shell: false,
                exclusive: true,
            }));
        }
    };
    if ids.first() != Some(&expected.identity.pane_id) {
        return Ok(None);
    }
    let mut command = crate::tmux::tmux_query_command_for_socket(&expected.server.socket);
    command.args([
        "display-message", "-p", "-t", &expected.identity.pane_id,
        "#{n:socket_path}|#{socket_path}|#{session_id}|#{pane_id}|#{pane_pid}|#{pid}|#{pane_dead}|#{session_windows}|#{window_panes}|#{window_linked}|#{window_linked_sessions}|#{pane_current_command}|#{pane_start_command}",
    ]);
    let output = deadline.run(&mut command)?;
    #[cfg(test)]
    let output = {
        let mut output = output;
        owned_probe_test_support::observe(&mut output);
        output
    };
    anyhow::ensure!(
        output.status.success(),
        "tmux pane observation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = std::str::from_utf8(&output.stdout)?;
    let (length, data) = stdout
        .trim_end_matches(['\r', '\n'])
        .split_once('|')
        .ok_or_else(|| anyhow::anyhow!("missing tmux socket length"))?;
    let length = length.parse::<usize>()?;
    let socket = data
        .get(..length)
        .ok_or_else(|| anyhow::anyhow!("invalid tmux socket length"))?;
    let suffix = data
        .get(length..)
        .and_then(|rest| rest.strip_prefix('|'))
        .ok_or_else(|| anyhow::anyhow!("malformed tmux socket field"))?;
    let mut parts = suffix.splitn(11, '|');
    let fields: [Option<&str>; 11] = std::array::from_fn(|_| parts.next());
    let [Some(session_id), Some(pane_id), Some(pane_pid), Some(server_pid), Some(dead), Some(windows), Some(panes), Some(linked), Some(linked_sessions), Some(command), Some(start_command)] =
        fields
    else {
        bail!("malformed tmux pane observation");
    };
    let linked = match linked {
        "0" => false,
        "1" => true,
        _ => bail!("inconclusive tmux window sharing"),
    };
    // tmux 3.4 reports a grouped window only in the count, later versions only in the flag.
    let exclusive = (
        windows.parse::<u32>()?,
        panes.parse::<u32>()?,
        linked_sessions.parse::<u32>()?,
    ) == (1, 1, 1)
        && !linked;
    let pid: u32 = server_pid.parse()?;
    let probe = classify_pane_probe(true, dead, &[]);
    anyhow::ensure!(
        probe == PaneProbe::Dead || (probe == PaneProbe::Alive && !command.is_empty()),
        "inconclusive tmux pane observation"
    );
    let pane_pid = if pane_pid.is_empty() {
        None
    } else {
        Some(pane_pid.parse::<u32>()?)
    };
    // Some tmux versions hide the displayed corpse PID; the server may still retain it internally.
    let process_matches =
        pane_pid == expected.identity.pane_pid || (probe == PaneProbe::Dead && pane_pid.is_none());
    if session_id != expected.identity.session_id
        || pane_id != expected.identity.pane_id
        || !process_matches
        || socket != expected.server.socket
        || pid != expected.server.pid
    {
        return Ok(None);
    }
    let shell =
        is_pane_running_shell_command(command, start_command.contains(PANE_ENV_FILE_PREFIX));
    Ok(Some(OwnedPaneProbe {
        state: probe,
        shell,
        exclusive,
    }))
}

pub struct RestoredShell {
    observation: crate::session::LegacyToolObservation,
    birth: crate::process::ProcessBirthIdentity,
    command: String,
    image: Option<String>,
}

fn match_tmux_fields<const N: usize>(initial: String, fields: [(&str, String); N]) -> String {
    fields
        .into_iter()
        .fold(initial, |condition, (field, value)| {
            format!("#{{&&:{condition},#{{==:#{{{field}}},{value}}}}}")
        })
}

fn restored_shell_condition(name: &str) -> String {
    let supported =
        "#{m/r:^(3[.]([4-9]|[1-9][0-9]+)|([4-9]|[1-9][0-9]+)[.][0-9]+)[a-z]*$,#{version}}";
    match_tmux_fields(
        supported.into(),
        [
            (
                "session_name",
                crate::tmux::Session::tmux_format_literal(name),
            ),
            ("pane_dead", "0".into()),
            ("session_windows", "1".into()),
            ("session_attached", "0".into()),
            ("window_panes", "1".into()),
            ("window_linked", "0".into()),
            ("window_linked_sessions", "1".into()),
            ("@aoe_kind", String::new()),
            ("@aoe_tool_owner", String::new()),
            ("@aoe_tool_retirement", String::new()),
            ("after-display-message", String::new()),
            ("after-rename-session", String::new()),
            ("command-error", String::new()),
            ("session-renamed", String::new()),
        ],
    )
}

// tmux 3.4 expands hook arrays to empty strings. Check both scopes before renaming.
fn shell_hooks_clear(socket: &str, session_id: &str) -> Result<bool> {
    let output = crate::tmux::TmuxCommandDeadline::new().run(
        crate::tmux::tmux_query_command_for_socket(socket).args([
            "show-hooks",
            "-g",
            ";",
            "show-hooks",
            "-t",
            session_id,
        ]),
    )?;
    anyhow::ensure!(output.status.success(), "shell hook inspection failed");
    Ok(!std::str::from_utf8(&output.stdout)?.lines().any(|line| {
        matches!(
            line.split_once('['),
            Some((
                "after-display-message"
                    | "after-rename-session"
                    | "session-renamed"
                    | "command-error",
                _
            ))
        )
    }))
}

impl RestoredShell {
    pub fn observe(name: &str) -> Result<Option<Self>> {
        let target = format!("={name}:");
        let quote = crate::tmux::Session::tmux_command_format_string;
        let probe = format!(
            "list-panes -t {} -F {}",
            quote(&target),
            quote(PHYSICAL_PANE_FORMAT)
        );
        let output = crate::tmux::TmuxCommandDeadline::new().run(
            crate::tmux::tmux_query_command().args([
                "if-shell",
                "-t",
                &target,
                "-F",
                &restored_shell_condition(name),
                &probe,
            ]),
        )?;
        if !output.status.success() && crate::tmux::tmux_no_server_running(&output.stderr) {
            return Ok(None);
        }
        anyhow::ensure!(output.status.success(), "restored shell inspection failed");
        if output.stdout.is_empty() {
            return Ok(None);
        }
        let (observation, state, command, protected) =
            parse_physical_pane(std::str::from_utf8(&output.stdout)?, name, None)?;
        if state != PaneProbe::Alive || !is_pane_running_shell_command(command, protected) {
            return Ok(None);
        }
        let pid = observation.identity.pane_pid.expect("live shell");
        if !crate::process::shell_leads_foreground_session(pid)? {
            return Ok(None);
        }
        let birth = crate::process::process_birth_identity(pid)?
            .ok_or_else(|| anyhow::anyhow!("restored shell birth unavailable"))?;
        let image = crate::process::foreground_image_identity(pid)?;
        Ok(Some(Self {
            observation,
            birth,
            command: command.to_owned(),
            image,
        }))
    }

    pub fn observation(&self) -> &crate::session::LegacyToolObservation {
        &self.observation
    }

    pub fn destination(&self) -> String {
        format!(
            "restored-shell-{}-{}",
            self.observation.server.pid,
            self.observation.identity.pane_pid.expect("live shell")
        )
    }

    pub fn move_aside(&self, name: &str, aside: &str) -> Result<()> {
        let pane = &self.observation;
        let pid = pane.identity.pane_pid.expect("live shell");
        anyhow::ensure!(
            shell_hooks_clear(&pane.server.socket, &pane.identity.session_id)?
                && crate::process::process_birth_is_live(pane.server.pid, &pane.server.birth)?
                && crate::process::process_birth_is_live(pid, &self.birth)?
                && crate::process::foreground_image_identity(pid)? == self.image
                && crate::process::shell_leads_foreground_session(pid)?,
            crate::tmux::InputTargetChanged
        );
        let quote = crate::tmux::Session::tmux_command_string_literal;
        let target = quote(&pane.identity.session_id);
        let literal = crate::tmux::Session::tmux_format_literal;
        let destination = literal(aside);
        let aside = quote(aside);
        let effect = format!(
            "rename-session -t {target} {aside} ; display-message -t {target} -p aoe-shell-moved"
        );
        let condition = match_tmux_fields(
            format!(
                "#{{&&:{},#{{==:#{{N/s:{destination}}},0}}}}",
                restored_shell_condition(name)
            ),
            [
                ("session_id", literal(&pane.identity.session_id)),
                ("pane_id", literal(&pane.identity.pane_id)),
                ("pane_pid", pid.to_string()),
                ("pid", pane.server.pid.to_string()),
                ("socket_path", literal(&pane.server.socket)),
                ("pane_current_command", literal(&self.command)),
            ],
        );
        let output = crate::tmux::TmuxCommandDeadline::new().run(
            crate::tmux::tmux_query_command_for_socket(&pane.server.socket).args([
                "if-shell",
                "-t",
                &format!("={name}:.{}", pane.identity.pane_id),
                "-F",
                &condition,
                &effect,
            ]),
        )?;
        if !output.status.success() && crate::tmux::tmux_no_server_running(&output.stderr) {
            return Err(crate::tmux::InputTargetChanged.into());
        }
        anyhow::ensure!(output.status.success(), "shell move outcome not confirmed");
        match std::str::from_utf8(&output.stdout)?.trim() {
            "aoe-shell-moved" => Ok(()),
            "" => Err(crate::tmux::InputTargetChanged.into()),
            _ => bail!("shell move outcome not confirmed"),
        }
    }
}

/// The tmux server checks the same dead pane identity in the command that removes it.
pub(crate) fn remove_owned_dead_pane(
    expected: &crate::session::LegacyToolObservation,
) -> Result<()> {
    remove_owned_pane(expected, true)
}

/// Remove only the captured exclusive pane, with topology checked in the same tmux command.
pub(crate) fn remove_owned_pane(
    expected: &crate::session::LegacyToolObservation,
    expected_dead: bool,
) -> Result<()> {
    let identity = &expected.identity;
    let literal = crate::tmux::Session::tmux_format_literal;
    let session = format!("#{{==:#{{session_id}},{}}}", literal(&identity.session_id));
    let pane = format!("#{{==:#{{pane_id}},{}}}", literal(&identity.pane_id));
    let process = match (identity.pane_pid, expected_dead) {
        (Some(pid), false) => format!(
            "#{{&&:#{{==:#{{pane_dead}},0}},#{{==:#{{pane_pid}},{pid}}}}}"
        ),
        (Some(pid), true) => format!(
            "#{{&&:#{{==:#{{pane_dead}},1}},#{{||:#{{==:#{{pane_pid}},{pid}}},#{{==:#{{pane_pid}},}}}}}}"
        ),
        // A legacy corpse has no live process identity. Require it to remain a corpse.
        (None, true) => "#{&&:#{==:#{pane_dead},1},#{==:#{pane_pid},}}".to_owned(),
        (None, false) => bail!("live pane process identity unavailable"),
    };
    let server = format!(
        "#{{&&:#{{==:#{{pid}},{}}},#{{==:#{{socket_path}},{}}}}}",
        expected.server.pid,
        literal(&expected.server.socket)
    );
    let exclusive = "#{&&:#{&&:#{==:#{session_windows},1},#{==:#{window_panes},1}},\
                     #{&&:#{==:#{window_linked},0},#{==:#{window_linked_sessions},1}}}";
    let ownership = format!("#{{&&:#{{&&:{session},{pane}}},#{{&&:{process},{server}}}}}");
    let condition = format!("#{{&&:{ownership},{exclusive}}}");
    let target = crate::tmux::Session::tmux_command_string_literal(&identity.session_id);
    let effect = format!("kill-session -t {target} ; display-message -p aoe-probe-stopped");
    let pane_target = crate::tmux::Session::tmux_command_string_literal(&identity.pane_id);
    // display-message expands time formats, which can consume the '%' in pane IDs.
    let refusal = crate::tmux::Session::tmux_command_format_string(&ownership);
    let refusal = format!(
        "if-shell -t {pane_target} -F {refusal} \
         \"display-message -p aoe-probe-non-exclusive\" \"display-message -p aoe-probe-unproven\""
    );
    let mut command = crate::tmux::tmux_query_command_for_socket(&expected.server.socket);
    command.args([
        "if-shell",
        "-t",
        &identity.pane_id,
        "-F",
        &condition,
        &effect,
        &refusal,
    ]);
    #[cfg(any(test, debug_assertions))]
    owned_probe_test_support::before_removal(expected);
    let output = crate::tmux::run_kill(&mut command)?;
    anyhow::ensure!(
        output.status.success(),
        "owned pane removal failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    match std::str::from_utf8(&output.stdout)?
        .lines()
        .find(|line| line.starts_with("aoe-probe-"))
    {
        Some("aoe-probe-stopped") => {}
        Some("aoe-probe-non-exclusive") => {
            return Err(crate::session::LaunchIndeterminateCause::NonExclusivePane.into());
        }
        _ => bail!(
            "owned pane changed before removal: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    }
    crate::tmux::refresh_session_cache();
    Ok(())
}

/// Probe the first pane without treating lookup failures as disappearance.
pub fn probe_pane(session_name: &str) -> PaneProbe {
    if session_name.is_empty() {
        return PaneProbe::Missing;
    }
    // The first pane by id order, never the active one: `^` follows focus,
    // and `.0` is base-index sensitive. `list-panes` order is index order.
    let deadline = crate::tmux::TmuxCommandDeadline::new();
    let first = match first_window_pane_ids_classified(session_name, &deadline, None) {
        PaneListLookup::Panes(ids) => ids,
        PaneListLookup::Missing => return PaneProbe::Missing,
        PaneListLookup::Unknown(_) => return PaneProbe::Unknown,
    };
    let Some(first) = first.into_iter().next() else {
        return PaneProbe::Missing;
    };
    probe_pane_at(&first, &deadline)
}

/// The first `len` hex digits of the parts' SHA-256, for tmux names that must not collide.
pub(crate) fn name_digest(parts: &[&str], len: usize) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(parts.join("\0"));
    let mut hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    hex.truncate(len);
    hex
}

/// The identity of the session's first pane, while its program runs.
pub fn input_pane(name: &str) -> Option<crate::session::LegacyToolObservation> {
    let deadline = crate::tmux::TmuxCommandDeadline::new();
    let (pane, state, _) = observe_pane(name, &deadline).ok()??;
    (state == PaneProbe::Alive).then_some(pane)
}

/// The tmux sessions of `kind` whose name starts with `prefix`, each with whether its program
/// ended. `None` when that can't be told: without tmux, or without a folder for its output.
pub(crate) fn running_by_kind(
    kind: crate::tmux::SessionKind,
    prefix: &str,
) -> Result<Option<std::collections::HashMap<String, bool>>> {
    let output =
        match crate::tmux::run_tmux_command_with_timeout(crate::tmux::tmux_query_command().args([
            "list-panes",
            "-a",
            "-F",
            "#{@aoe_kind}|#{pane_dead}|#{session_name}",
        ])) {
            Ok(output) if output.status.success() => output,
            Ok(output) if crate::tmux::tmux_no_server_running(&output.stderr) => {
                return Ok(Some(Default::default()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(output) => anyhow::bail!("{}", String::from_utf8_lossy(&output.stderr).trim()),
            Err(error) => return Err(error.into()),
        };
    // An agent's title can give it a name with this prefix. The program has the first pane, as in
    // `probe_pane`; reversed, so that it is the one kept.
    let running = String::from_utf8_lossy(&output.stdout)
        .lines()
        .rev()
        .filter_map(|line| line.split_once('|'))
        .filter(|(marker, _)| crate::tmux::SessionKind::from_marker(marker) == Some(kind))
        .filter_map(|(_, view)| view.split_once('|'))
        .filter(|(_, name)| name.starts_with(prefix))
        .map(|(dead, name)| (name.to_owned(), dead == "1"))
        .collect();
    Ok(Some(running))
}

/// Whether the session's program is known to have ended; false when tmux did not answer.
pub fn pane_ended(session_name: &str) -> bool {
    matches!(
        probe_pane(session_name),
        PaneProbe::Missing | PaneProbe::Dead
    )
}

/// Whether `pane` still is the session's first pane and its program runs. An error when tmux did
/// not answer.
pub fn is_input_pane(name: &str, pane: &crate::session::LegacyToolObservation) -> Result<bool> {
    let current = input_pane(name);
    anyhow::ensure!(current.is_some() || pane_ended(name), "tmux did not answer");
    Ok(current.as_ref() == Some(pane))
}

/// [`probe_pane`] of the pane `target` names.
fn probe_pane_at(target: &str, deadline: &crate::tmux::TmuxCommandDeadline) -> PaneProbe {
    // `tmux_query_command`, not `tmux_command`: `classify_pane_probe` matches
    // the ENOENT marker in tmux's `error connecting to <socket> (<strerror>)`,
    // and glibc localizes `strerror` by `LC_MESSAGES`.
    let mut command = crate::tmux::tmux_query_command();
    command.args(["display-message", "-t", target, "-p", "#{pane_dead}"]);
    let Ok(output) = deadline.run(&mut command) else {
        return PaneProbe::Unknown;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    classify_pane_probe(output.status.success(), stdout.trim(), &output.stderr)
}

/// [`is_pane_dead`] of the pane `target` names.
pub(crate) fn is_pane_dead_at(target: &str) -> bool {
    probe_pane_at(target, &crate::tmux::TmuxCommandDeadline::new()) == PaneProbe::Dead
}

pub(super) fn is_pane_id(pane: &str) -> bool {
    pane.strip_prefix('%')
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|ch| ch.is_ascii_digit()))
}

pub fn first_pane_id(session_name: &str) -> Option<String> {
    first_pane_id_with_deadline(session_name, &crate::tmux::TmuxCommandDeadline::new())
}

/// Whether `session` holds `pane`, a `#{pane_id}`, and on the server `server_pid` when given.
/// Lists the session's panes rather than resolving `pane`, because a window linked into several
/// sessions resolves through whichever was active last, and a moved pane keeps its id.
pub(crate) fn session_holds_pane(
    session: &str,
    server_pid: Option<&str>,
    pane: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> bool {
    let target = format!("={session}:");
    let mut command = crate::tmux::tmux_query_command();
    command.args([
        "list-panes",
        "-s",
        "-t",
        &target,
        "-F",
        "#{pid}\t#{pane_id}",
    ]);
    deadline.run(&mut command).is_ok_and(|out| {
        out.status.success()
            && std::str::from_utf8(&out.stdout).is_ok_and(|lines| {
                lines.lines().any(|line| {
                    line.split_once('\t').is_some_and(|(pid, id)| {
                        id == pane && server_pid.is_none_or(|want| want == pid)
                    })
                })
            })
    })
}

pub fn first_pane_id_with_deadline(
    session_name: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Option<String> {
    first_window_pane_ids_with_deadline(session_name, deadline)?
        .into_iter()
        .next()
}

/// An empty tmux server answers session-scoped commands with `no current
/// target`; a successful `list-sessions` that omits `name` proves absence.
fn no_current_target_proves_absent(
    stderr: &str,
    name: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> bool {
    stderr
        .lines()
        .any(|line| line.trim() == "no current target")
        && deadline
            .run(crate::tmux::tmux_query_command().args(["list-sessions", "-F", "#{session_name}"]))
            .is_ok_and(|inventory| {
                inventory.status.success()
                    && std::str::from_utf8(&inventory.stdout).is_ok_and(|names| {
                        !names.split_terminator('\n').any(|session| session == name)
                    })
            })
}

enum PaneListLookup {
    Panes(Vec<String>),
    Missing,
    Unknown(anyhow::Error),
}

pub(super) fn session_confirmed_absent(
    stderr: &[u8],
    session_name: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> bool {
    let message = String::from_utf8_lossy(stderr);
    tmux_no_server_running(stderr)
        || message
            .lines()
            .any(|line| line.trim().starts_with("can't find session:"))
        || no_current_target_proves_absent(&message, session_name, deadline)
}

fn first_window_pane_ids_classified(
    session_name: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
    socket: Option<&str>,
) -> PaneListLookup {
    let target = format!("={session_name}:");
    let mut command = socket.map_or_else(
        crate::tmux::tmux_query_command,
        crate::tmux::tmux_query_command_for_socket,
    );
    command.args([
        "list-panes",
        "-s",
        "-t",
        &target,
        "-F",
        "#{window_index} #{pane_index} #{pane_id}",
    ]);
    let output = match deadline.run(&mut command) {
        Ok(output) => output,
        Err(error) => return PaneListLookup::Unknown(error.into()),
    };
    if !output.status.success() {
        return if session_confirmed_absent(&output.stderr, session_name, deadline) {
            PaneListLookup::Missing
        } else {
            PaneListLookup::Unknown(anyhow::anyhow!(
                "tmux pane lookup failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ))
        };
    }
    let stdout = match String::from_utf8(output.stdout) {
        Ok(stdout) => stdout,
        Err(error) => return PaneListLookup::Unknown(error.into()),
    };
    let indexed =
        stdout
            .lines()
            .map(|line| {
                let (window, rest) = line.split_once(' ')?;
                let (index, id) = rest.split_once(' ')?;
                let window: u32 = window.parse().ok()?;
                let index: u32 = index.parse().ok()?;
                let digits = id.strip_prefix('%')?;
                (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
                    .then_some((window, index, id.to_string()))
            })
            .collect::<Option<Vec<_>>>();
    let Some(mut indexed) = indexed else {
        return PaneListLookup::Unknown(anyhow::anyhow!("malformed tmux pane inventory"));
    };
    indexed.sort_by_key(|(window, index, _)| (*window, *index));
    let Some((first_window, _, _)) = indexed.first() else {
        return if stdout.trim().is_empty() {
            PaneListLookup::Missing
        } else {
            PaneListLookup::Unknown(anyhow::anyhow!("malformed tmux pane inventory"))
        };
    };
    let first_window = *first_window;
    PaneListLookup::Panes(
        indexed
            .into_iter()
            .take_while(|(window, _, _)| *window == first_window)
            .map(|(_, _, id)| id)
            .collect(),
    )
}

pub(crate) fn first_window_pane_ids_with_deadline(
    session_name: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Option<Vec<String>> {
    match first_window_pane_ids_classified(session_name, deadline, None) {
        PaneListLookup::Panes(ids) => Some(ids),
        PaneListLookup::Missing | PaneListLookup::Unknown(_) => None,
    }
}

/// Pure classification of one `#{pane_dead}` probe, split out from the real
/// tmux call so the failure taxonomy is unit-testable without a socket.
pub(crate) fn classify_pane_probe(succeeded: bool, stdout: &str, stderr: &[u8]) -> PaneProbe {
    match stdout {
        "1" => PaneProbe::Dead,
        "0" => PaneProbe::Alive,
        "" if succeeded || tmux_no_server_running(stderr) => PaneProbe::Missing,
        _ => PaneProbe::Unknown,
    }
}

/// Whether `session_name`'s agent pane exists and its process has exited.
///
/// A session tmux cannot find reads as `false`, not `true`: every caller of
/// this pairs it with an `exists()` check, so folding "missing" into "dead"
/// here would make an absent session look like a dead pane. Callers that
/// treat an absent session as terminal (the session-id poller, which holds no
/// separate existence gate) use [`probe_pane`] instead.
pub fn is_pane_dead(session_name: &str) -> bool {
    probe_pane(session_name) == PaneProbe::Dead
}

/// Whether any pane in any window of `session_name` may still run a process.
/// An unreadable answer counts as live: only a confirmed absence frees the checkout.
pub(crate) fn session_has_live_pane(session_name: &str) -> bool {
    let target = format!("={session_name}:");
    let mut cmd = crate::tmux::tmux_query_command();
    cmd.args(["list-panes", "-s", "-t", &target, "-F", "#{pane_dead}"]);
    let Ok(output) = crate::tmux::run_tmux_command_with_timeout(&mut cmd) else {
        return true;
    };
    classify_live_panes(output.status.success(), &output.stdout, &output.stderr)
}

fn classify_live_panes(succeeded: bool, stdout: &[u8], stderr: &[u8]) -> bool {
    if !succeeded {
        let stderr = String::from_utf8_lossy(stderr);
        let gone = tmux_no_server_running(stderr.as_bytes())
            || stderr
                .lines()
                .any(|line| line.trim().starts_with("can't find session:"));
        return !gone;
    }
    stdout.is_empty()
        || String::from_utf8_lossy(stdout)
            .lines()
            .any(|l| l.trim() != "1")
}

pub(crate) fn pane_current_command(session_name: &str) -> Option<String> {
    pane_current_command_at(&first_pane_id(session_name)?)
}

/// [`pane_current_command`] of the pane `target` names.
pub(crate) fn pane_current_command_at(target: &str) -> Option<String> {
    crate::tmux::tmux_query_command()
        .args([
            "display-message",
            "-t",
            target,
            "-p",
            "#{pane_current_command}",
        ])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn shell_pane_screen(
    target: &str,
    command_override: bool,
    bare_prompt: bool,
) -> Option<String> {
    let header = format!(
        "#{{pane_pid}}\t#{{pane_current_command}}\t#{{m:*{PANE_ENV_FILE_PREFIX}*,#{{pane_start_command}}}}"
    );
    let output = super::run_tmux_command_with_timeout(crate::tmux::tmux_query_command().args([
        "display-message",
        "-t",
        target,
        "-p",
        &header,
        ";",
        "capture-pane",
        "-t",
        target,
        "-p",
        "-e",
    ]))
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let (metadata, screen) = std::str::from_utf8(&output.stdout).ok()?.split_once('\n')?;
    let mut fields = metadata.splitn(3, '\t');
    let pid = fields.next()?;
    let command = fields.next()?;
    let protected = fields.next()? != "0";
    if !is_shell_command(command) {
        return None;
    }
    if command_override || protected {
        let pid = pid.parse().ok()?;
        if !bare_prompt
            || crate::process::foreground_group_leader(pid)
                .ok()
                .flatten()?
                == pid
        {
            return None;
        }
    }
    Some(strip_ansi(screen))
}

/// How many rows the pane `target` shows.
pub(crate) fn pane_height_at(target: &str) -> Option<usize> {
    crate::tmux::tmux_query_command()
        .args(["display-message", "-t", target, "-p", "#{pane_height}"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
}

/// The terminal title the pane's program published over OSC, for callers
/// outside the batched poll that reads it as part of [`crate::tmux::PaneMetadata`].
///
/// Only `display-message`'s own trailing newline comes off, where the sibling
/// helpers above trim: the batched read does not trim either, and a title is
/// matched by `^`-anchored rules, so trimming here would let the same pane
/// read one way through the poller and another through `aoe session capture`.
pub(crate) fn pane_title(session_name: &str) -> Option<String> {
    pane_title_at(&format!("={session_name}:^"))
}

/// [`pane_title`] of the pane `target` names.
pub(crate) fn pane_title_at(target: &str) -> Option<String> {
    crate::tmux::tmux_query_command()
        .args(["display-message", "-t", target, "-p", "#{pane_title}"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| strip_display_delimiter(&s).to_string())
}

/// Drop the single newline `display-message -p` appends, and only that one.
/// Trimming every trailing newline would also eat one the title itself
/// carried, which is the difference between reporting a title and reporting a
/// truncated one.
fn strip_display_delimiter(raw: &str) -> &str {
    raw.strip_suffix('\n').unwrap_or(raw)
}

pub(crate) fn pane_start_command_is_protected(session_name: &str) -> bool {
    first_pane_id(session_name).is_some_and(|first| pane_start_command_is_protected_at(&first))
}

/// [`pane_start_command_is_protected`] of the pane `target` names.
pub(crate) fn pane_start_command_is_protected_at(target: &str) -> bool {
    crate::tmux::tmux_query_command()
        .args([
            "display-message",
            "-t",
            target,
            "-p",
            "#{pane_start_command}",
        ])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|command| command.contains(PANE_ENV_FILE_PREFIX))
}

// Shells that indicate the agent is not running (the pane was restored by
// tmux-resurrect, the agent crashed back to a prompt, or the user exited).
const KNOWN_SHELLS: &[&str] = &[
    "bash", "zsh", "sh", "fish", "dash", "ksh", "tcsh", "csh", "nu", "pwsh",
];

pub fn is_shell_command(cmd: &str) -> bool {
    let normalized = cmd.strip_prefix('-').unwrap_or(cmd);
    KNOWN_SHELLS.contains(&normalized)
}

pub fn is_pane_running_shell_command(
    current_command: &str,
    pane_start_command_is_protected: bool,
) -> bool {
    is_shell_command(current_command) && !pane_start_command_is_protected
}

pub fn is_pane_running_shell(session_name: &str) -> bool {
    let Some(current_command) = pane_current_command(session_name) else {
        return false;
    };
    if !is_shell_command(&current_command) {
        return false;
    }
    // The protected env launch script runs under a POSIX shell, which tmux
    // reports while the agent is alive; that wrapper is not a prompt.
    is_pane_running_shell_command(
        &current_command,
        pane_start_command_is_protected(session_name),
    )
}

/// Stock tmux keys, under the prefix, that take a client out of a session:
/// `L` is `switch-client -l`, `d` is `detach-client`.
pub(crate) const SWITCH_BACK_KEY: &str = "L";
pub(crate) const DETACH_KEY: &str = "d";

/// Whether this process runs inside a tmux client. Attaching from inside is a
/// `switch-client` of that client; from outside it is a fresh `attach-session`.
pub(crate) fn inside_tmux() -> bool {
    std::env::var("TMUX").is_ok()
}

/// The key hint for coming back to aoe after this process attaches in tmux
/// mode. From outside tmux the attach is an `attach-session`, undone by
/// `prefix d`. From inside tmux it is a `switch-client`, undone by
/// `prefix L`, but with no client to switch (an inherited `TMUX`) it falls
/// back to `attach-session`, so the hint names both keys.
pub fn attach_return_hint() -> String {
    attach_return_hint_for(inside_tmux())
}

pub(crate) fn attach_return_hint_for(inside_tmux: bool) -> String {
    if inside_tmux {
        format!("{SWITCH_BACK_KEY} (or {DETACH_KEY})")
    } else {
        DETACH_KEY.to_string()
    }
}

/// Returns the tmux prefix key formatted for display (e.g. "Ctrl+a", "Ctrl+b").
/// Reads `tmux show-option -gv prefix` once on first call and caches the
/// result; falls back to "Ctrl+b" if tmux is unavailable or the option can't
/// be parsed. The prefix can't change while AOE is running, so caching avoids
/// per-render-frame subprocess calls from the welcome dialog.
pub fn tmux_prefix_display() -> &'static str {
    static CACHE: OnceLock<String> = OnceLock::new();
    CACHE.get_or_init(|| {
        let raw = crate::tmux::tmux_command()
            .args(["show-option", "-gv", "prefix"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        format_tmux_prefix(&raw)
    })
}

/// Kill a session, accepting only confirmed session or server absence.
/// Callers refresh the session cache after success.
pub(crate) fn kill_session_if_present(name: &str) -> Result<()> {
    let output = crate::tmux::run_kill(crate::tmux::tmux_query_command().args([
        "kill-session",
        "-t",
        &format!("={name}"),
    ]))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let absent = crate::tmux::tmux_no_server_running(&output.stderr)
            || stderr
                .lines()
                .any(|line| line.trim().starts_with("can't find session:"));
        if !absent {
            let confirmed_missing = no_current_target_proves_absent(
                &stderr,
                name,
                &crate::tmux::TmuxCommandDeadline::new(),
            );
            if !confirmed_missing {
                bail!("Failed to kill tmux session '{}': {}", name, stderr);
            }
        }
    }
    Ok(())
}

/// Retire independent terminals even when tool ownership cannot be settled.
pub fn kill_ancillary_sessions_for_id(id: &str) -> Result<()> {
    use crate::tmux::{
        ToolPaneOwner, ToolSession, CONTAINER_TERMINAL_PREFIX, TERMINAL_PREFIX, TOOL_PREFIX,
    };
    let mut errors = Vec::new();
    let protected = match ToolSession::settle_pending_retirements_for(id) {
        Ok((protected, failures)) => {
            errors.extend(failures.into_iter().map(|error| format!("{error:#}")));
            Some(protected)
        }
        Err(error) => {
            errors.push(format!("Tool retirement inventory: {error:#}"));
            None
        }
    };
    let panes = crate::tmux::batch_pane_metadata();
    let suffix = super::id_suffix(id);
    let sweep = |name: &str, metadata: Option<&crate::tmux::PaneMetadata>| -> Result<()> {
        if name.starts_with(TOOL_PREFIX) {
            if !name.ends_with(&suffix) {
                return Ok(());
            }
            let Some(protected) = &protected else {
                return Ok(());
            };
            let metadata =
                metadata.ok_or_else(|| anyhow::anyhow!("Tool pane inventory unavailable"))?;
            let tool_name = match &metadata.tool_owner {
                ToolPaneOwner::Named {
                    instance_id,
                    tool_name,
                } if instance_id == id => tool_name,
                ToolPaneOwner::Named { .. } => return Ok(()),
                _ => {
                    bail!("Tool {name} has no verified owner; confirm its ownership before cleanup")
                }
            };
            if protected.contains(tool_name) {
                return Ok(());
            }
            let snapshot = panes
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error:#}"))?;
            let tool = ToolSession::from_snapshot(id, "", tool_name, snapshot)?;
            return tool.kill_verified(
                id,
                tool_name,
                &ToolSession::legacy_identity(metadata)?,
                metadata.server.as_deref(),
            );
        }
        let indexed =
            name.starts_with(TERMINAL_PREFIX) || name.starts_with(CONTAINER_TERMINAL_PREFIX);
        let selected = indexed
            && name.rsplit_once(&suffix).is_some_and(|(_, tail)| {
                tail.is_empty()
                    || tail.strip_prefix("_t").is_some_and(|index| {
                        !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
                    })
            });
        if selected {
            let pid = match metadata {
                Some(metadata) => metadata.pane_pid,
                None => crate::process::get_pane_pid(name),
            };
            if let Some(pid) = pid {
                crate::process::kill_process_tree(pid);
            }
            kill_session_if_present(name)?;
        }
        Ok(())
    };
    match &panes {
        Ok(panes) => {
            for (name, metadata) in panes {
                if let Err(error) = sweep(name, Some(metadata)) {
                    errors.push(format!("{name}: {error:#}"));
                }
            }
        }
        Err(error) => {
            errors.push(format!("Pane inventory: {error:#}"));
            let fallback = (|| -> Result<()> {
                let mut command = crate::tmux::tmux_query_command();
                command.args(["list-sessions", "-F", "#{session_name}"]);
                let output = crate::tmux::TmuxCommandDeadline::new().run(&mut command)?;
                if !output.status.success() {
                    anyhow::ensure!(
                        crate::tmux::tmux_no_server_running(&output.stderr),
                        "Ancillary tmux inventory failed: {}",
                        String::from_utf8_lossy(&output.stderr),
                    );
                    return Ok(());
                }
                for name in std::str::from_utf8(&output.stdout)?.lines() {
                    if let Err(error) = sweep(name, None) {
                        errors.push(format!("{name}: {error:#}"));
                    }
                }
                Ok(())
            })();
            if let Err(error) = fallback {
                errors.push(format!("{error:#}"));
            }
        }
    }
    crate::tmux::refresh_session_cache();
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("Ancillary cleanup incomplete: {}", errors.join("; "))
    }
}

/// Convert tmux's raw prefix notation (e.g. "C-a", "M-b", "F12") to the
/// display form shown in UI hints. Preserves case from tmux so users see the
/// same letter they typed in `~/.tmux.conf`.
fn format_tmux_prefix(raw: &str) -> String {
    if let Some(key) = raw.strip_prefix("C-") {
        format!("Ctrl+{key}")
    } else if let Some(key) = raw.strip_prefix("M-") {
        format!("Alt+{key}")
    } else if !raw.is_empty() {
        raw.to_string()
    } else {
        "Ctrl+b".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_preserves_unicode_and_handles_malformed_sequences() {
        for (label, input, expected) in [
            ("plain Unicode", "前🦀café後", "前🦀café後"),
            ("CSI Unicode", "前\x1b[31m🦀\x1b[0m後", "前🦀後"),
            ("BEL Unicode", "前\x1b]0;标题\x07🦀後", "前🦀後"),
            ("ST Unicode", "前\x1b]0;标题\x1b\\🦀後", "前🦀後"),
            ("adjacent CSI", "a\x1b[31m\x1b[0mz", "az"),
            ("adjacent OSC", "a\x1b]a\x07\x1b]b\x1b\\z", "az"),
            (
                "mixed sequences",
                "a\x1b]t\x07\x1b[31mb\x1b]t\x1b\\c",
                "abc",
            ),
            ("BEL before ST", "a\x1b]t\x07b\x1b\\c", "ab\x1b\\c"),
            ("ST before BEL", "a\x1b]t\x1b\\b\x07c", "ab\x07c"),
            ("repeated CSI", "a\x1b[\x1b[31mz", "az"),
            ("repeated ESC", "a\x1b\x1b[31mz", "az"),
            (
                "ESC before literal brackets",
                "\x1b\x1b[0m[31mred",
                "[31mred",
            ),
            ("repeated OSC", "a\x1b]x\x1b]y\x07z", "az"),
            ("overlapping CSI OSC", "a\x1b[0\x1b]title\x1b\\z", "az"),
            ("incomplete CSI", "前\x1b[31🦀", "前"),
            ("bare CSI", "前\x1b[", "前"),
            ("incomplete OSC", "前\x1b]标题🦀", "前\x1b]标题🦀"),
            ("incomplete OSC CSI", "a\x1b]🦀\x1b[31mb", "a\x1b]🦀b"),
            ("incomplete OSCs", "a\x1b]🦀\x1b]标题", "a\x1b]🦀\x1b]标题"),
            ("bare ESC", "前\x1b", "前\x1b"),
            ("unknown escape", "前\x1bX🦀", "前\x1bX🦀"),
            ("nonletter CSI final", "a\x1b[1~rest", "aest"),
            ("empty", "", ""),
        ] {
            assert_eq!(strip_ansi(input), expected, "{label}");
        }
    }

    #[test]
    fn strip_ansi_hostile_input_is_panic_free() {
        let mut rng = crate::tmux::hostile_input::Rng::new(0x6351_a451);
        for case in 0..10_000 {
            let bytes = rng.stream();
            let input = String::from_utf8_lossy(&bytes);
            let output = strip_ansi(&input);
            let mut remaining = input.chars();
            for ch in output.chars() {
                assert!(remaining.any(|candidate| candidate == ch), "case {case}");
            }
        }
    }

    #[test]
    fn strip_ansi_dense_megabyte_is_linear() {
        let repetitions = 1024 * 1024 / 6;
        let mut input = "\x1b[31mx".repeat(repetitions);
        input.push('🦀');
        let started = std::time::Instant::now();
        let output = strip_ansi(&input);
        let elapsed = started.elapsed();
        assert_eq!(output, format!("{}🦀", "x".repeat(repetitions)));
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "stripping dense ANSI took {elapsed:?}"
        );
    }

    #[test]
    fn birth_inventory_accepts_only_unchanged_preexisting_panes() {
        let birth = |id: &str| crate::process::ProcessBirthIdentity {
            boot_id: "inventory-test-boot".into(),
            start_id: id.into(),
        };
        for case in [
            "dead-with-pid",
            "dead-without-pid",
            "dead-pid-changed",
            "dead-pid-disappeared",
            "dead-pid-appeared",
            "new-pane",
            "server-birth-changed",
            "socket-changed",
            "alive-unchanged",
            "alive-birth-changed",
            "alive-to-dead",
            "dead-to-alive",
        ] {
            let alive = case.starts_with("alive-");
            let prior = PaneBirthInventory {
                socket: "/tmp/inventory-test.sock".into(),
                server: Some(crate::session::TmuxServerIdentity {
                    socket: "/tmp/inventory-test.sock".into(),
                    pid: 7001,
                    birth: birth("server"),
                }),
                panes: vec![InventoriedPane {
                    identity: crate::session::LegacyToolIdentity {
                        session_id: "$1".into(),
                        pane_id: "%1".into(),
                        pane_pid: (!matches!(case, "dead-without-pid" | "dead-pid-appeared"))
                            .then_some(7002),
                    },
                    birth: alive.then(|| birth("pane")),
                }],
            };
            let mut current = prior.clone();
            match case {
                "dead-pid-changed" => current.panes[0].identity.pane_pid = Some(7003),
                "dead-pid-disappeared" => current.panes[0].identity.pane_pid = None,
                "dead-pid-appeared" => current.panes[0].identity.pane_pid = Some(7002),
                "new-pane" => current.panes[0].identity.pane_id = "%2".into(),
                "server-birth-changed" => {
                    current.server.as_mut().unwrap().birth = birth("other-server")
                }
                "socket-changed" => current.socket.push_str("-other"),
                "alive-birth-changed" => current.panes[0].birth = Some(birth("other-pane")),
                "alive-to-dead" => current.panes[0].birth = None,
                "dead-to-alive" => current.panes[0].birth = Some(birth("pane")),
                _ => {}
            }
            assert_eq!(
                current.ensure_only_preexisting_panes(&prior).is_ok(),
                matches!(
                    case,
                    "dead-with-pid" | "dead-without-pid" | "alive-unchanged"
                ),
                "{case}"
            );
        }
    }

    /// US1 (issue #3349): a tmux.conf that sets a prefix key but never touches
    /// clipboard still gets aoe's `set-clipboard` passthrough under
    /// `clipboard = "auto"`, and each option defers independently of the
    /// others.
    #[test]
    #[serial_test::serial]
    fn test_user_config_silent_on_option_still_applies_auto() {
        use crate::session::config::{resolve_tmux_setting, TmuxSetting, TmuxSettingAction};
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(tmp.path());
        let tmux_conf = tmp.path().join(".tmux.conf");

        // All `auto`: the default config.
        let config = Config::default();
        let mouse_on = vec![";", "set-option", "-t", "aoe_x", "mouse", "on"];
        let clipboard = vec![
            ";",
            "set-option",
            "-q",
            "-s",
            "set-clipboard",
            "on",
            ";",
            "set-option",
            "-q",
            "-w",
            "-t",
            "aoe_x",
            "allow-passthrough",
            "on",
        ];

        // (a) Prefix key only: aoe still applies its mouse and clipboard writes.
        std::fs::write(&tmux_conf, "set -g prefix C-a\n").unwrap();
        let mut args: Vec<String> = Vec::new();
        append_tmux_setting_args(&mut args, "aoe_x", &config);
        let mut expected = mouse_on.clone();
        expected.extend(clipboard.clone());
        assert_eq!(
            args, expected,
            "a prefix-only tmux.conf must not defer clipboard"
        );
        // A config existing at all does defer the status bar (coarse by
        // design), pinning its WhenUserHasAnyConfig wiring.
        assert_eq!(
            resolve_tmux_setting(TmuxSetting::StatusBar, &config),
            TmuxSettingAction::LeaveToUser
        );

        // (b) User takes set-clipboard: only the clipboard writes defer.
        std::fs::write(&tmux_conf, "set -g prefix C-a\nset -s set-clipboard on\n").unwrap();
        let mut args: Vec<String> = Vec::new();
        append_tmux_setting_args(&mut args, "aoe_x", &config);
        assert_eq!(
            args, mouse_on,
            "set-clipboard must defer only the clipboard writes"
        );

        // (c) User takes mouse: only the mouse write defers.
        std::fs::write(&tmux_conf, "set -g prefix C-a\nset -g mouse on\n").unwrap();
        let mut args: Vec<String> = Vec::new();
        append_tmux_setting_args(&mut args, "aoe_x", &config);
        assert_eq!(args, clipboard, "mouse must defer only the mouse write");
    }

    fn tmux_available() -> bool {
        crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn kill_session_if_present_requires_successful_exact_name_absence_proof() {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(case) = std::env::var("AOE_TEST_TMUX_ABSENCE_CHILD") {
            let target = if case == "whitespace" {
                " proof|target "
            } else {
                "proof|target"
            };
            let result = kill_session_if_present(target);
            if case == "prefix" {
                assert!(
                    result.is_ok(),
                    "a different exact name must not block absence proof"
                );
            } else {
                let error =
                    result.expect_err("unproven inventory must retain the original kill failure");
                assert!(error.to_string().contains("no current target"));
            }
            assert!(
                crate::tmux::batch_pane_metadata().is_err(),
                "pane absence needs a successful empty session inventory, case={case}"
            );
            return;
        }
        for case in [
            "present",
            "whitespace",
            "nonzero",
            "invalid-utf8",
            "exec-error",
            "prefix",
        ] {
            let root = tempfile::tempdir().unwrap();
            let binary = root.path().join("tmux");
            let listing = match case {
                "present" => r"printf 'proof|target\n'",
                "whitespace" => r"printf ' proof|target \n'",
                "nonzero" => "exit 2",
                "invalid-utf8" => r"printf '\377\n'",
                "prefix" => r"printf 'proof|target-other\n'",
                _ => "exit 3",
            };
            let remove = if case == "exec-error" {
                r#"/bin/rm "$0""#
            } else {
                ":"
            };
            std::fs::write(
                &binary,
                format!(
                    r#"#!/bin/sh
case " $* " in
  *" kill-session "*) printf 'no current target\n' >&2; {remove}; exit 1;;
  *" list-panes "*) printf 'no current target\n' >&2; exit 1;;
  *" list-sessions "*) {listing};;
  *) exit 42;;
esac
"#
                ),
            )
            .unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "tmux::utils::tests::kill_session_if_present_requires_successful_exact_name_absence_proof", "--nocapture"])
                .env("AOE_TEST_TMUX_ABSENCE_CHILD", case)
                .env("AOE_TMUX_SOCKET", root.path().join("socket"))
                .env("HOME", root.path())
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("PATH", root.path());
            let output =
                crate::process::run_with_timeout(&mut child, crate::tmux::TMUX_COMMAND_TIMEOUT * 2)
                    .unwrap()
                    .expect("forged inventory client must complete");
            assert!(
                output.status.success(),
                "case={case}\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn kill_session_if_present_rejects_invalid_socket_paths() {
        if std::env::var_os("AOE_TEST_TMUX_KILL_CHILD").is_some() {
            assert_eq!(probe_pane("proof-target"), PaneProbe::Unknown);
            assert!(
                kill_session_if_present("proof-target").is_err(),
                "a connection error must not claim the session was removed"
            );
            let _home = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let instance = crate::session::Instance::new("proof", "/tmp");
            let results = [
                ("agent", instance.kill_locked()),
                (
                    "ancillary enumeration",
                    kill_ancillary_sessions_for_id(&instance.id),
                ),
                (
                    "host",
                    crate::tmux::TerminalSession::new(&instance.id, "proof")
                        .unwrap()
                        .kill(),
                ),
                (
                    "container",
                    crate::tmux::ContainerTerminalSession::new(&instance.id, "proof")
                        .unwrap()
                        .kill(),
                ),
                (
                    "tool",
                    crate::tmux::ToolSession::new(&instance.id, "proof", "tool").kill_verified(
                        &instance.id,
                        "tool",
                        &crate::session::LegacyToolIdentity {
                            session_id: "$1".into(),
                            pane_id: "%1".into(),
                            pane_pid: Some(1),
                        },
                        None,
                    ),
                ),
            ];
            for (kind, result) in results {
                assert!(
                    result.is_err(),
                    "{kind} kill concealed an inaccessible server"
                );
            }
            crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            for structured in [false, true] {
                use crate::session::deletion::{DeletionRequest, PurgeTransaction};
                let mut row = crate::session::Instance::new("purge proof", "");
                row.source_profile = "socket-proof".into();
                row.status = crate::session::Status::Stopped;
                row.scratch = true;
                if structured {
                    row.runtime = crate::session::View::Structured;
                }
                let path = crate::session::scratch::provision_scratch_dir(&row.id).unwrap();
                row.project_path = path.to_string_lossy().into_owned();
                std::fs::write(path.join("payload"), b"retain while runtime is unknown").unwrap();
                let store = crate::session::Storage::new_unwatched("socket-proof").unwrap();
                store
                    .update(|rows, _| {
                        rows.push(row.clone());
                        Ok(())
                    })
                    .unwrap();
                let request = DeletionRequest {
                    session_id: row.id.clone(),
                    instance: row,
                    delete_worktree: false,
                    delete_branch: false,
                    delete_sandbox: false,
                    force_delete: false,
                    detach_hooks: true,
                    keep_scratch: false,
                };
                let Ok(transaction) = PurgeTransaction::reserve(store, request, None).unwrap()
                else {
                    panic!("purge must be admitted");
                };
                let transaction = transaction.run_hooks().unwrap();
                let result = if structured {
                    transaction
                        .begin_irreversible(None)
                        .unwrap()
                        .finish(|_, _| Ok(()))
                } else {
                    transaction.complete()
                };
                assert!(
                    !result.success,
                    "purge claimed success without a reachable tmux server"
                );
                assert_eq!(
                    std::fs::read(path.join("payload")).unwrap(),
                    b"retain while runtime is unknown"
                );
            }

            return;
        }
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let not_directory = root.path().join("not-a-directory");
        std::fs::write(&not_directory, b"not a socket directory").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tmux::utils::tests::kill_session_if_present_rejects_invalid_socket_paths",
                "--nocapture",
            ])
            .env("AOE_TEST_TMUX_KILL_CHILD", "1")
            .env("AOE_TMUX_SOCKET", not_directory.join("socket"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn ancillary_teardown_preserves_other_sessions_and_exact_name_peers() {
        if std::env::var_os("AOE_TEST_ANCILLARY_KILL_CHILD").is_some() {
            use crate::tmux::test_helpers::TmuxTestSession;
            use crate::tmux::{ContainerTerminalSession, Session, TerminalSession, ToolSession};
            let _home = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let id = "abc12345-owned";
            let owned = [
                TerminalSession::generate_name(id, "old title"),
                TerminalSession::generate_name_indexed(id, "another title", 12),
                ContainerTerminalSession::generate_name_indexed(id, "container", 3),
                ToolSession::generate_name(id, "removed config", "old-tool"),
            ];
            let missing = ToolSession::generate_name(id, "absent", "prefix");
            let peers = [
                Session::generate_name(id, "agent"),
                TerminalSession::generate_name("xyz98765-peer", "peer"),
                format!("{}_topic", owned[0]),
                format!("{missing}_peer"),
            ];
            let sessions: Vec<_> = owned
                .iter()
                .chain(&peers)
                .map(|name| TmuxTestSession::from_name(name.clone()))
                .collect();
            for session in &sessions {
                let output = crate::tmux::tmux_command()
                    .args([
                        "-f",
                        "/dev/null",
                        "new-session",
                        "-d",
                        "-s",
                        session.name(),
                        "sleep 120",
                    ])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            let marker = serde_json::to_string(&(id, "old-tool")).unwrap();
            let tool_session_id = crate::tmux::test_helpers::pane_field(&owned[3], "#{session_id}");
            assert!(crate::tmux::tmux_command()
                .args([
                    "set-option",
                    "-t",
                    &tool_session_id,
                    "@aoe_tool_owner",
                    &marker,
                ])
                .status()
                .unwrap()
                .success());
            assert_eq!(
                crate::process::get_pane_pid(&missing),
                None,
                "an absent session must not resolve a peer process"
            );
            kill_session_if_present(&missing).unwrap();
            kill_ancillary_sessions_for_id(id).unwrap();
            let output = crate::tmux::tmux_query_command()
                .args(["list-sessions", "-F", "#{session_name}"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let names: std::collections::HashSet<_> = std::str::from_utf8(&output.stdout)
                .unwrap()
                .lines()
                .collect();
            for name in &owned {
                assert!(
                    !names.contains(name.as_str()),
                    "owned session survived: {name}"
                );
            }
            for name in &peers {
                assert!(
                    names.contains(name.as_str()),
                    "unselected session was killed: {name}"
                );
            }
            return;
        }
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tmux::utils::tests::ancillary_teardown_preserves_other_sessions_and_exact_name_peers", "--nocapture"])
            .env("AOE_TEST_ANCILLARY_KILL_CHILD", "1")
            .env("AOE_TMUX_SOCKET", root.path().join("tmux.sock"))
            .env("HOME", root.path())
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(test)]
mod pane_probe_tests {
    use super::*;

    fn create_observed_test_pane(
        instance: &crate::session::Instance,
        root: &std::path::Path,
    ) -> crate::session::LegacyToolObservation {
        let session = instance.tmux_session().unwrap();
        let observation = session
            .create_with_size_env_and_container_env(
                root.to_str().unwrap(),
                Some("exec sleep 120"),
                None,
                "default",
                &[],
                &[],
                None,
            )
            .unwrap()
            .expect("real creation must return its captured pane identity");
        crate::tmux::test_helpers::wait_for_pane_command(&observation.identity.pane_id, "sleep");
        observation
    }

    #[test]
    #[serial_test::serial]
    fn live_pane_guard_refuses_a_captured_pane_that_exited() {
        use crate::tmux::test_helpers::{pane_field, wait_for_pane_dead, TmuxTestSession};

        crate::tmux::test_helpers::require_tmux!();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let instance =
            crate::session::Instance::new("live-to-corpse", root.path().to_str().unwrap());
        let session = instance.tmux_session().unwrap();
        let _pane = TmuxTestSession::from_name(session.name());
        let expected = create_observed_test_pane(&instance, root.path());
        assert_eq!(pane_field(&expected.identity.pane_id, "#{pane_dead}"), "0");
        assert!(expected.identity.pane_pid.is_some());
        assert!(crate::tmux::tmux_command()
            .args([
                "set-option",
                "-p",
                "-t",
                &expected.identity.pane_id,
                "remain-on-exit",
                "on",
            ])
            .status()
            .unwrap()
            .success());
        assert!(crate::tmux::tmux_command()
            .args(["send-keys", "-t", &expected.identity.pane_id, "C-c"])
            .status()
            .unwrap()
            .success());
        wait_for_pane_dead(&expected.identity.pane_id);

        // A corpse that already existed in both complete inventories is not a
        // new birth, and still cannot be consumed by the old live receipt.
        let prior = capture_pane_birth_inventory(
            Some(&expected.server.socket),
            &crate::tmux::TmuxCommandDeadline::new(),
        )
        .unwrap();
        let dead = prior
            .panes
            .iter()
            .find(|pane| pane.identity.pane_id == expected.identity.pane_id)
            .expect("the existing corpse remains in the complete inventory");
        assert!(dead.birth.is_none());
        let current = capture_pane_birth_inventory(
            Some(&expected.server.socket),
            &crate::tmux::TmuxCommandDeadline::new(),
        )
        .unwrap();
        let current_dead = current
            .panes
            .iter()
            .find(|pane| pane.identity.pane_id == expected.identity.pane_id)
            .expect("the same existing corpse remains in the second inventory");
        assert!(current_dead.birth.is_none());
        assert_eq!(current_dead.identity, dead.identity);
        current.ensure_only_preexisting_panes(&prior).unwrap();

        let removed = remove_owned_pane(&expected, false);
        assert!(
            removed.is_err(),
            "a live-process authorization must not consume a corpse: {removed:?}"
        );
        assert_eq!(pane_field(&expected.identity.pane_id, "#{pane_dead}"), "1");
        assert!(session.exists_live());
    }

    #[test]
    #[serial_test::serial]
    fn live_pane_guard_classifies_an_atomic_peer_split_as_non_exclusive() {
        use crate::tmux::test_helpers::{pane_field, TmuxTestSession};

        crate::tmux::test_helpers::require_tmux!();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let instance =
            crate::session::Instance::new("atomic-peer-split", root.path().to_str().unwrap());
        let session = instance.tmux_session().unwrap();
        let _pane = TmuxTestSession::from_name(session.name());
        let expected = create_observed_test_pane(&instance, root.path());
        let _split = owned_probe_test_support::SharedBeforeRemoval::install(
            expected.server.socket.clone(),
            expected.identity.pane_id.clone(),
            |target| {
                let output = crate::tmux::tmux_command()
                    .args([
                        "split-window",
                        "-t",
                        &target.identity.pane_id,
                        "exec sleep 60",
                    ])
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
            },
        );

        let error = remove_owned_pane(&expected, false).unwrap_err();
        assert_eq!(
            error.downcast_ref::<crate::session::LaunchIndeterminateCause>(),
            Some(&crate::session::LaunchIndeterminateCause::NonExclusivePane),
            "{error:#}"
        );
        assert_eq!(
            pane_field(&expected.identity.pane_id, "#{window_panes}"),
            "2"
        );
        assert!(session.exists_live());
    }

    #[test]
    #[serial_test::serial]
    fn dead_pane_cleanup_never_kills_a_peer_pane() {
        use crate::tmux::test_helpers::{
            pane_field, wait_for_pane_command, wait_for_pane_dead, TmuxTestSession,
        };

        crate::tmux::test_helpers::require_tmux!();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let instance = crate::session::Instance::new("shared-probe", root.path().to_str().unwrap());
        let session = instance.tmux_session().unwrap();
        let _pane = TmuxTestSession::from_name(session.name());
        let expected = create_observed_test_pane(&instance, root.path());
        assert!(crate::tmux::tmux_command()
            .args([
                "set-option",
                "-p",
                "-t",
                &expected.identity.pane_id,
                "remain-on-exit",
                "on"
            ])
            .status()
            .unwrap()
            .success());
        assert!(crate::tmux::tmux_command()
            .args(["send-keys", "-t", &expected.identity.pane_id, "C-c"])
            .status()
            .unwrap()
            .success());
        wait_for_pane_dead(&expected.identity.pane_id);
        let peer = crate::tmux::tmux_command()
            .args([
                "split-window",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                &expected.identity.pane_id,
                "exec sleep 120",
            ])
            .output()
            .unwrap();
        assert!(
            peer.status.success(),
            "{}",
            String::from_utf8_lossy(&peer.stderr)
        );
        let peer_id = std::str::from_utf8(&peer.stdout).unwrap().trim().to_owned();
        wait_for_pane_command(&peer_id, "sleep");
        let pid = pane_field(&peer_id, "#{pane_pid}").parse().unwrap();
        let birth = crate::process::process_birth_identity(pid)
            .unwrap()
            .unwrap();
        let removed = remove_owned_dead_pane(&expected);
        assert!(
            removed.is_err(),
            "shared session must refuse cleanup: {removed:?}"
        );
        assert_eq!(pane_field(&peer_id, "#{pane_dead}"), "0");
        assert!(crate::process::process_birth_is_live(pid, &birth).unwrap());
    }

    /// The failure taxonomy the session-id poller depends on: a recognized
    /// "gone" stays Missing, an unrecognized failure never folds into it, so
    /// a poller that has seen the target alive is not stopped by two
    /// unexpected probes.
    #[test]
    fn classify_pane_probe_splits_missing_from_unknown() {
        use std::str::from_utf8;

        assert_eq!(classify_pane_probe(true, "0", &[]), PaneProbe::Alive);
        assert_eq!(classify_pane_probe(true, "1", &[]), PaneProbe::Dead);

        // Precise "gone": the name did not resolve (exit 0, empty stdout),
        // or tmux reported no server / a dead socket file.
        assert_eq!(classify_pane_probe(true, "", &[]), PaneProbe::Missing);
        let no_server = b"no server running on /tmp/tmux-501/default\n";
        assert_eq!(
            classify_pane_probe(false, "", no_server),
            PaneProbe::Missing
        );
        let enoent = b"error connecting to /tmp/tmux-501/default (No such file or directory)\n";
        assert_eq!(classify_pane_probe(false, "", enoent), PaneProbe::Missing);

        // Unexpected failures stay Unknown: the poller's alive-seen guard
        // only stops on two Missing probes.
        let eacces = b"error connecting to /tmp/tmux-501/default (Permission denied)\n";
        assert_eq!(classify_pane_probe(false, "", eacces), PaneProbe::Unknown);
        let enotsock =
            b"error connecting to /tmp/tmux-501/default (Socket operation on non-socket)\n";
        assert_eq!(classify_pane_probe(false, "", enotsock), PaneProbe::Unknown);
        assert_eq!(
            classify_pane_probe(false, "", b"garbage\n"),
            PaneProbe::Unknown
        );

        // Malformed stdout is not a resolvable shape either.
        assert_eq!(
            classify_pane_probe(true, "garbage", &[]),
            PaneProbe::Unknown
        );
        assert_eq!(classify_pane_probe(false, "0", &[]), PaneProbe::Alive);
        assert_eq!(classify_pane_probe(false, "1", &[]), PaneProbe::Dead);

        // The bytes really are valid UTF-8 in the shapes above, matching the
        // lossy conversion probe_pane performs.
        assert!(from_utf8(no_server).is_ok());
        assert!(from_utf8(enoent).is_ok());
    }

    #[test]
    fn live_pane_classification_fails_safe() {
        let cases: [(&str, bool, &[u8], &[u8], bool); 8] = [
            ("all dead", true, b"1\n1\n", b"", false),
            ("secondary alive", true, b"1\n0\n", b"", true),
            ("first alive", true, b"0\n1\n", b"", true),
            ("empty success", true, b"", b"", true),
            ("garbage output", true, b"?\n", b"", true),
            (
                "session gone",
                false,
                b"",
                b"can't find session: x\n",
                false,
            ),
            (
                "no server",
                false,
                b"",
                b"no server running on /tmp/s\n",
                false,
            ),
            ("other failure", false, b"", b"boom\n", true),
        ];
        for (case, ok, out, err, expected) in cases {
            assert_eq!(classify_live_panes(ok, out, err), expected, "{case}");
        }
    }
}
