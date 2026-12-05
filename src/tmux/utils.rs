//! tmux utility functions

use super::tmux_no_server_running;
use crate::session::config::{
    resolve_tmux_setting, tmux_setting_writes, Config, TmuxOptionWrite, TmuxSetting,
};
use anyhow::{bail, Result};
use std::sync::OnceLock;

pub(crate) const PANE_ENV_FILE_PREFIX: &str = "aoe-pane-env-";

pub fn strip_ansi(content: &str) -> String {
    let mut result = strip_osc_st(content);

    while let Some(start) = result.find("\x1b[") {
        let rest = &result[start + 2..];
        let end_offset = rest
            .find(|c: char| c.is_ascii_alphabetic())
            .map(|i| i + 1)
            .unwrap_or(rest.len());
        result = format!("{}{}", &result[..start], &result[start + 2 + end_offset..]);
    }

    while let Some(start) = result.find("\x1b]") {
        if let Some(end) = result[start..].find('\x07') {
            result = format!("{}{}", &result[..start], &result[start + end + 1..]);
        } else {
            break;
        }
    }

    result
}

/// Only targets ST-terminated (`\x1b\\`) OSC sequences; BEL-terminated ones
/// must pass through unchanged since downstream parsers handle those correctly.
pub(crate) fn strip_osc_st(content: &str) -> String {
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
pub(crate) enum PaneProbe {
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

#[cfg(test)]
pub(crate) mod owned_probe_test_support {
    type Callback = Box<dyn FnMut(&mut std::process::Output)>;
    type RemovalCallback = Box<dyn FnOnce(&crate::session::LegacyToolObservation)>;
    thread_local! {
        static OBSERVER: std::cell::RefCell<Option<Callback>> = const { std::cell::RefCell::new(None) };
        static EXPIRE_REMOVAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static BEFORE_REMOVAL: std::cell::RefCell<Option<RemovalCallback>> = const { std::cell::RefCell::new(None) };
    }
    pub(crate) struct Observer;
    impl Observer {
        pub(crate) fn install(callback: impl FnMut(&mut std::process::Output) + 'static) -> Self {
            OBSERVER.with(|slot| {
                assert!(slot.borrow().is_none());
                *slot.borrow_mut() = Some(Box::new(callback));
            });
            Self
        }
    }
    impl Drop for Observer {
        fn drop(&mut self) {
            OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
            EXPIRE_REMOVAL.with(|slot| slot.set(false));
        }
    }
    pub(crate) struct BeforeRemoval;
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
    impl Drop for BeforeRemoval {
        fn drop(&mut self) {
            BEFORE_REMOVAL.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    pub(super) fn before_removal(expected: &crate::session::LegacyToolObservation) {
        let callback = BEFORE_REMOVAL.with(|slot| slot.borrow_mut().take());
        if let Some(callback) = callback {
            callback(expected);
        }
    }
    pub(super) fn observe(output: &mut std::process::Output) {
        OBSERVER.with(|slot| {
            if let Some(callback) = slot.borrow_mut().as_mut() {
                callback(output);
            }
        });
    }
    pub(crate) fn expire_removal() {
        EXPIRE_REMOVAL.with(|slot| slot.set(true));
    }
    pub(super) fn removal_deadline(
        default: crate::tmux::TmuxCommandDeadline,
    ) -> crate::tmux::TmuxCommandDeadline {
        EXPIRE_REMOVAL.with(|slot| {
            if slot.get() {
                crate::tmux::TmuxCommandDeadline::expiring_after_commands(0)
            } else {
                default
            }
        })
    }
}

/// A complete physical census used only to refuse an unrecorded birth.
/// This is not a birth receipt and cannot authorize adoption or cleanup.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PaneBirthInventory {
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
    pub(crate) fn socket(&self) -> &str {
        &self.socket
    }

    pub(crate) fn receipt_present(
        &self,
        receipt: &crate::session::LegacyToolObservation,
    ) -> Result<bool> {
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

    pub(crate) fn ensure_only_preexisting_panes(&self, prior: &Self) -> Result<()> {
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
pub(crate) fn capture_pane_birth_inventory(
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
pub(crate) fn observe_pane(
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
    inspect_physical_pane(pane, None, deadline).map(Some)
}

/// Attest the pane selected by the live route without trusting a bare pane id.
pub(crate) fn observe_checked_pane(
    session_name: &str,
    pane: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Result<Option<crate::session::LegacyToolObservation>> {
    let Some((first, state, _)) = observe_pane(session_name, deadline)? else {
        return Ok(None);
    };
    if pane != first.identity.pane_id {
        return observe_selected_pane(session_name, &first, pane, deadline);
    }
    let owned = state == PaneProbe::Alive
        && session_holds_pane(
            session_name,
            Some(&first.server.pid.to_string()),
            pane,
            deadline,
        );
    Ok(owned.then_some(first))
}

/// Attest a live pin against first-pane evidence already captured for lifecycle preparation.
pub(crate) fn observe_selected_pane(
    session_name: &str,
    first: &crate::session::LegacyToolObservation,
    pane: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Result<Option<crate::session::LegacyToolObservation>> {
    let (checked, state, _) = inspect_physical_pane(pane, Some(&first.server.socket), deadline)?;
    let owned = state == PaneProbe::Alive
        && checked.server == first.server
        && checked.identity.session_id == first.identity.session_id
        && session_holds_pane(
            session_name,
            Some(&first.server.pid.to_string()),
            pane,
            deadline,
        );
    Ok(owned.then_some(checked))
}

fn inspect_physical_pane(
    pane: &str,
    socket: Option<&str>,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Result<(crate::session::LegacyToolObservation, PaneProbe, bool)> {
    let mut command = socket.map_or_else(
        crate::tmux::tmux_query_command,
        crate::tmux::tmux_query_command_for_socket,
    );
    command.args([
        "display-message", "-p", "-t", pane,
        "#{n:socket_path}|#{socket_path}|#{session_id}|#{pane_id}|#{pane_pid}|#{pid}|#{pane_dead}|#{pane_current_command}|#{pane_start_command}",
    ]);
    let output = deadline.run(&mut command)?;
    anyhow::ensure!(output.status.success(), "physical pane inspection failed");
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
    let mut parts = suffix.splitn(7, '|');
    let fields: [Option<&str>; 7] = std::array::from_fn(|_| parts.next());
    let [Some(session_id), Some(pane_id), Some(pane_pid), Some(server_pid), Some(dead), Some(current_command), Some(start_command)] =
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
    anyhow::ensure!(
        pane_id == pane && !socket.is_empty(),
        "physical pane changed during inspection"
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
    let shell = is_pane_running_shell_command(
        current_command,
        start_command.contains(PANE_ENV_FILE_PREFIX),
    );
    Ok((observation, state, shell))
}

fn probe_owned_pane_with<T>(
    session_name: Option<&str>,
    expected: &crate::session::LegacyToolObservation,
    deadline: &crate::tmux::TmuxCommandDeadline,
    require_first: bool,
    inspect: impl FnOnce(&str, bool) -> T,
) -> Result<Option<(PaneProbe, T, bool)>> {
    anyhow::ensure!(
        crate::process::process_birth_is_live(expected.server.pid, &expected.server.birth)?,
        "original tmux server is unavailable"
    );
    // Lifecycle probes and first-pane input require the original first pane.
    // An explicitly selected pane can be in any window; its identity is checked below.
    let inventory = require_first.then(|| {
        let socket = Some(expected.server.socket.as_str());
        match session_name {
            Some(name) => first_window_pane_ids_classified(name, deadline, socket),
            None => pane_ids_for_target_classified(
                &format!("{}:", expected.identity.session_id),
                deadline,
                socket,
            ),
        }
    });
    match inventory {
        None => {}
        Some(PaneListLookup::Panes(ids)) => {
            if ids.first() != Some(&expected.identity.pane_id) {
                return Ok(None);
            }
        }
        Some(PaneListLookup::Unknown(error)) => return Err(error),
        Some(PaneListLookup::Missing) => {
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
            return Ok(Some((PaneProbe::Missing, inspect("", false), true)));
        }
    }
    let mut command = crate::tmux::tmux_query_command_for_socket(&expected.server.socket);
    command.args([
        "display-message", "-p", "-t", &expected.identity.pane_id,
        "#{n:socket_path}|#{socket_path}|#{session_id}|#{pane_id}|#{pane_pid}|#{pid}|#{pane_dead}|#{session_windows}|#{window_panes}|#{window_linked}|#{pane_current_command}|#{pane_start_command}",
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
    let mut parts = suffix.splitn(10, '|');
    let fields: [Option<&str>; 10] = std::array::from_fn(|_| parts.next());
    let [Some(session_id), Some(pane_id), Some(pane_pid), Some(server_pid), Some(dead), Some(windows), Some(panes), Some(linked), Some(command), Some(start_command)] =
        fields
    else {
        bail!("malformed tmux pane observation");
    };
    let linked = match linked {
        "0" => false,
        "1" => true,
        _ => bail!("inconclusive tmux window sharing"),
    };
    let exclusive = (windows.parse::<u32>()?, panes.parse::<u32>()?) == (1, 1) && !linked;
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
    Ok(Some((
        probe,
        inspect(command, start_command.contains(PANE_ENV_FILE_PREFIX)),
        exclusive,
    )))
}

/// The tmux server checks the same dead pane identity in the command that removes it.
pub(crate) fn remove_owned_dead_pane(
    expected: &crate::session::LegacyToolObservation,
) -> Result<()> {
    remove_owned_pane(expected, true)
}

pub(crate) fn remove_owned_pane(
    expected: &crate::session::LegacyToolObservation,
    expected_dead: bool,
) -> Result<()> {
    let identity = &expected.identity;
    anyhow::ensure!(
        crate::process::process_birth_is_live(expected.server.pid, &expected.server.birth)?,
        "original tmux server is unavailable"
    );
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
        (None, true) => "#{&&:#{==:#{pane_dead},1},#{==:#{pane_pid},}}".to_owned(),
        (None, false) => bail!("live pane process identity unavailable"),
    };
    let server = format!(
        "#{{&&:#{{==:#{{pid}},{}}},#{{==:#{{socket_path}},{}}}}}",
        expected.server.pid,
        literal(&expected.server.socket)
    );
    let exclusive =
        "#{&&:#{==:#{session_windows},1},#{&&:#{==:#{window_panes},1},#{==:#{window_linked},0}}}";
    let condition =
        format!("#{{&&:#{{&&:{session},{pane}}},#{{&&:#{{&&:{process},{server}}},{exclusive}}}}}");
    let target = crate::tmux::Session::tmux_command_string_literal(&identity.session_id);
    let effect = format!("kill-session -t {target} ; display-message -p aoe-probe-stopped");
    let mut command = crate::tmux::tmux_query_command_for_socket(&expected.server.socket);
    command.args([
        "if-shell",
        "-t",
        &identity.pane_id,
        "-F",
        &condition,
        &effect,
    ]);
    let deadline = crate::tmux::TmuxCommandDeadline::new();
    #[cfg(test)]
    let deadline = owned_probe_test_support::removal_deadline(deadline);
    #[cfg(test)]
    owned_probe_test_support::before_removal(expected);
    let output = deadline.run(&mut command)?;
    anyhow::ensure!(
        output.status.success()
            && std::str::from_utf8(&output.stdout)?
                .lines()
                .any(|line| line == "aoe-probe-stopped"),
        "owned dead pane changed before removal: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    crate::tmux::refresh_session_cache();
    Ok(())
}
/// Probe the first pane without treating lookup failures as disappearance.
pub(crate) fn probe_pane(session_name: &str) -> PaneProbe {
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

pub(crate) fn first_pane_id_with_deadline(
    session_name: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Option<String> {
    first_window_pane_ids_with_deadline(session_name, deadline)?
        .into_iter()
        .next()
}

/// A successful inventory on the same server proves the exact target absent.
fn no_current_target_proves_absent(
    stderr: &str,
    target: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
    socket: Option<&str>,
) -> bool {
    if !stderr
        .lines()
        .any(|line| line.trim() == "no current target")
    {
        return false;
    }
    let target = target.strip_suffix(':').unwrap_or(target);
    let name = target.strip_prefix('=');
    let mut command = socket.map_or_else(
        crate::tmux::tmux_query_command,
        crate::tmux::tmux_query_command_for_socket,
    );
    deadline
        .run(command.args(["list-sessions", "-F", "#{session_id} #{session_name}"]))
        .is_ok_and(|inventory| {
            inventory.status.success()
                && std::str::from_utf8(&inventory.stdout).is_ok_and(|rows| {
                    rows.split_terminator('\n').all(|row| {
                        row.split_once(' ').is_some_and(|(id, session)| {
                            id.strip_prefix('$').is_some_and(|digits| {
                                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                            }) && !session.is_empty()
                                && name.map_or(id != target, |name| session != name)
                        })
                    })
                })
        })
}

enum PaneListLookup {
    Panes(Vec<String>),
    Missing,
    Unknown(anyhow::Error),
}

/// Fresh observation of the pane this launch created. None means ownership changed.
pub(crate) fn probe_owned_pane(
    session_name: &str,
    expected: &crate::session::LegacyToolObservation,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Result<Option<OwnedPaneProbe>> {
    Ok(probe_owned_pane_with(
        Some(session_name),
        expected,
        deadline,
        true,
        is_pane_running_shell_command,
    )?
    .map(|(state, shell, exclusive)| OwnedPaneProbe {
        state,
        shell,
        exclusive,
    }))
}

pub(crate) fn probe_owned_pane_readiness(
    expected: &crate::session::LegacyToolObservation,
    deadline: &crate::tmux::TmuxCommandDeadline,
    require_first: bool,
) -> Result<Option<(PaneProbe, bool, String)>> {
    Ok(probe_owned_pane_with(
        None,
        expected,
        deadline,
        require_first,
        |command, protected| {
            (
                is_pane_running_shell_command(command, protected),
                command.to_owned(),
            )
        },
    )?
    .map(|(probe, (shell, command), _)| (probe, shell, command)))
}

fn first_window_pane_ids_classified(
    session_name: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
    socket: Option<&str>,
) -> PaneListLookup {
    pane_ids_for_target_classified(&format!("={session_name}:"), deadline, socket)
}

fn pane_ids_for_target_classified(
    target: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
    socket: Option<&str>,
) -> PaneListLookup {
    let mut command = socket.map_or_else(
        crate::tmux::tmux_query_command,
        crate::tmux::tmux_query_command_for_socket,
    );
    command.args([
        "list-panes",
        "-s",
        "-t",
        target,
        "-F",
        "#{window_index} #{pane_index} #{pane_id}",
    ]);
    let output = match deadline.run(&mut command) {
        Ok(output) => output,
        Err(error) => return PaneListLookup::Unknown(error.into()),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return if tmux_no_server_running(&output.stderr)
            || stderr
                .lines()
                .any(|line| line.trim().starts_with("can't find session:"))
            || no_current_target_proves_absent(&stderr, target, deadline, socket)
        {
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

pub(crate) fn is_shell_command(cmd: &str) -> bool {
    let normalized = cmd.strip_prefix('-').unwrap_or(cmd);
    KNOWN_SHELLS.contains(&normalized)
}

pub(crate) fn is_pane_running_shell_command(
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
    let target = format!("={name}");
    let output = crate::tmux::tmux_query_command()
        .args(["kill-session", "-t"])
        .arg(&target)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let absent = crate::tmux::tmux_no_server_running(&output.stderr)
            || stderr
                .lines()
                .any(|line| line.trim().starts_with("can't find session:"));
        if !absent {
            let confirmed_missing = no_current_target_proves_absent(
                &stderr,
                &target,
                &crate::tmux::TmuxCommandDeadline::new(),
                None,
            );
            if !confirmed_missing {
                bail!("Failed to kill tmux session '{}': {}", name, stderr);
            }
        }
    }
    Ok(())
}

/// Retire independent terminals even when tool ownership cannot be settled.
pub(crate) fn kill_ancillary_sessions_for_id(id: &str) -> Result<()> {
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

    /// One tmux `set-option` write form emits exactly its tmux tokens: scope
    /// flags, `-q` when quiet, and no target for the server scope. This pins
    /// the emitted-args contract the table rows must keep (issue #3349).
    #[test]
    fn attach_return_hint_names_both_keys_inside_tmux() {
        assert_eq!(attach_return_hint_for(true), "L (or d)");
        assert_eq!(attach_return_hint_for(false), "d");
    }

    #[test]
    fn birth_inventory_parser_accepts_only_complete_typed_pane_rows() {
        for (row, expected) in [
            ("7001|$1|%2||1", Some((7001, "$1", "%2", None, true))),
            (
                "7001|$1|%2|7002|1",
                Some((7001, "$1", "%2", Some(7002), true)),
            ),
            (
                "7001|$1|%2|7002|0",
                Some((7001, "$1", "%2", Some(7002), false)),
            ),
            ("7001|$|%2||1", None),
            ("7001|$1|%||1", None),
            ("7001|$x|%2||1", None),
            ("7001|$1|%x||1", None),
            ("7001|$1|%2|0|1", None),
            ("7001|$1|%2|2147483648|1", None),
            ("7001|$1|%2|-1|1", None),
            ("7001|$1|%2||0", None),
            ("7001|$1|%2|0|0", None),
            ("7001|$1|%2|2147483648|0", None),
            ("7001|$1|%2|7002|2", None),
            ("7001|$1|%2||2", None),
            ("7001|$1|%2|7002", None),
            ("7001|$1|%2|7002|1|extra", None),
            ("invalid|$1|%2|7002|1", None),
        ] {
            let parsed = parse_pane_birth_inventory_row(row);
            if let Some((server_pid, session_id, pane_id, pane_pid, dead)) = expected {
                let (actual_server, identity, actual_dead) =
                    parsed.unwrap_or_else(|error| panic!("{row}: {error:#}"));
                assert_eq!(actual_server, server_pid, "{row}");
                assert_eq!(identity.session_id, session_id, "{row}");
                assert_eq!(identity.pane_id, pane_id, "{row}");
                assert_eq!(identity.pane_pid, pane_pid, "{row}");
                assert_eq!(actual_dead, dead, "{row}");
            } else {
                assert!(parsed.is_err(), "malformed inventory accepted: {row}");
            }
        }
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

    #[test]
    fn test_tmux_option_write_emission() {
        use crate::session::config::TmuxOptionWrite;
        let cases = [
            (
                TmuxOptionWrite::Session {
                    option: "mouse",
                    value: "on",
                    quiet: false,
                },
                vec![";", "set-option", "-t", "aoe_x", "mouse", "on"],
            ),
            (
                TmuxOptionWrite::Session {
                    option: "mouse",
                    value: "off",
                    quiet: false,
                },
                vec![";", "set-option", "-t", "aoe_x", "mouse", "off"],
            ),
            (
                // No table row uses a quiet session write today; the arm
                // still exists, so pin its tokens like the other scopes.
                TmuxOptionWrite::Session {
                    option: "mouse",
                    value: "on",
                    quiet: true,
                },
                vec![";", "set-option", "-q", "-t", "aoe_x", "mouse", "on"],
            ),
            (
                TmuxOptionWrite::Server {
                    option: "set-clipboard",
                    value: "on",
                    quiet: true,
                },
                // No target: a server option must not be addressed per-session.
                vec![";", "set-option", "-q", "-s", "set-clipboard", "on"],
            ),
            (
                TmuxOptionWrite::Window {
                    option: "allow-passthrough",
                    value: "on",
                    quiet: true,
                },
                vec![
                    ";",
                    "set-option",
                    "-q",
                    "-w",
                    "-t",
                    "aoe_x",
                    "allow-passthrough",
                    "on",
                ],
            ),
        ];
        for (write, expected) in cases {
            let mut args: Vec<String> = Vec::new();
            append_tmux_setting_writes(&mut args, "aoe_x", std::slice::from_ref(&write));
            assert_eq!(args, expected, "{write:?}");
        }
    }

    /// The full (setting, action) -> writes matrix, straight from the table
    /// through the `tmux_setting_writes` seam. Covers the user stories at the
    /// table level (issue #3349): US1 (Clipboard/Apply declares the
    /// passthrough writes), US2 (ForceOff rows never carry a forced-on value;
    /// clipboard declares no "off"), US3 (every row maps through one seam, no
    /// per-helper branch).
    #[test]
    fn test_tmux_setting_writes_table() {
        use crate::session::config::{TmuxOptionWrite, TmuxSettingAction};
        use TmuxOptionWrite::{Server, Session, Window};
        use TmuxSettingAction::{Apply, ForceOff, LeaveToUser};
        let mouse_on = [Session {
            option: "mouse",
            value: "on",
            quiet: false,
        }];
        let mouse_off = [Session {
            option: "mouse",
            value: "off",
            quiet: false,
        }];
        let clipboard = [
            Server {
                option: "set-clipboard",
                value: "on",
                quiet: true,
            },
            Window {
                option: "allow-passthrough",
                value: "on",
                quiet: true,
            },
        ];
        let cases = [
            // The status bar is painted after creation with dynamic theme
            // values; it declares no creation-time writes for any action.
            (TmuxSetting::StatusBar, Apply, &[][..]),
            (TmuxSetting::StatusBar, ForceOff, &[][..]),
            (TmuxSetting::StatusBar, LeaveToUser, &[][..]),
            (TmuxSetting::Mouse, Apply, &mouse_on[..]),
            (TmuxSetting::Mouse, ForceOff, &mouse_off[..]),
            // LeaveToUser writes nothing at creation: a fresh session has no
            // session-scoped value aoe wrote to clear.
            (TmuxSetting::Mouse, LeaveToUser, &[][..]),
            (TmuxSetting::Clipboard, Apply, &clipboard[..]),
            // No expressible "off": unsetting would reach the user's server.
            (TmuxSetting::Clipboard, ForceOff, &[][..]),
            (TmuxSetting::Clipboard, LeaveToUser, &[][..]),
        ];
        for (setting, action, expected) in cases {
            assert_eq!(
                tmux_setting_writes(setting, action),
                expected,
                "{setting:?} {action:?}"
            );
        }
    }

    /// The public entry point: resolving the whole table and emitting in
    /// canonical order (mouse before clipboard). Explicit modes keep the
    /// assertions independent of the probe's result, and the isolated HOME
    /// keeps the probe itself away from the real user files (issue #3349,
    /// US2: no forced-on write survives `disabled`).
    #[test]
    #[serial_test::serial]
    fn test_append_tmux_setting_args_emits_rows_in_order() {
        use crate::session::config::TmuxSettingMode::{Disabled, Enabled};
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(tmp.path());

        let mut config = Config::default();
        let all_on = vec![
            ";",
            "set-option",
            "-t",
            "aoe_x",
            "mouse",
            "on",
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
        // (status_bar, mouse, clipboard)
        let cases = [
            ((Enabled, Enabled, Enabled), all_on.clone()),
            // The status bar never contributes at creation, whatever its mode.
            ((Disabled, Enabled, Enabled), all_on),
            (
                (Enabled, Disabled, Enabled),
                vec![
                    ";",
                    "set-option",
                    "-t",
                    "aoe_x",
                    "mouse",
                    "off",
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
                ],
            ),
            // A disabled clipboard declares no writes at all.
            (
                (Enabled, Disabled, Disabled),
                vec![";", "set-option", "-t", "aoe_x", "mouse", "off"],
            ),
            // And a disabled clipboard with mouse on emits just the mouse.
            (
                (Enabled, Enabled, Disabled),
                vec![";", "set-option", "-t", "aoe_x", "mouse", "on"],
            ),
        ];
        for ((status_bar, mouse, clipboard), expected) in cases {
            config.tmux.status_bar = status_bar;
            config.tmux.mouse = mouse;
            config.tmux.clipboard = clipboard;
            let mut args: Vec<String> = Vec::new();
            append_tmux_setting_args(&mut args, "aoe_x", &config);
            assert_eq!(
                args, expected,
                "status_bar={status_bar:?} mouse={mouse:?} clipboard={clipboard:?}"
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

    #[test]
    fn test_sanitize_session_name() {
        for (input, expected) in [
            ("my-project", "my-project"),
            ("my project", "my_project"),
            ("test/path", "test_path"),
            ("test.name", "test_name"),
            ("test@name", "test_name"),
            ("test:name", "test_name"),
            ("test-name_123", "test-name_123"),
            ("", ""),
        ] {
            assert_eq!(sanitize_session_name(input), expected, "{input:?}");
        }
        assert_eq!(sanitize_session_name("a".repeat(30).as_str()).len(), 20);
        let unicode = sanitize_session_name("test😀emoji");
        assert!(unicode.starts_with("test") && unicode.contains('_'));
        assert!(!unicode.contains('😀'));
    }

    #[test]
    fn test_strip_ansi() {
        // Covers SGR (single, compound, 256-color, truecolor), OSC terminated
        // by both BEL and ST, and passthrough of code-free input.
        let cases = [
            ("\x1b[32mgreen\x1b[0m", "green"),
            ("no codes here", "no codes here"),
            ("", ""),
            ("\x1b[1;34mbold blue\x1b[0m", "bold blue"),
            (
                "\x1b[1m\x1b[32mbold green\x1b[0m normal",
                "bold green normal",
            ),
            ("\x1b[38;5;196mred\x1b[0m", "red"),
            ("\x1b[38;2;255;100;50mRGB color\x1b[0m", "RGB color"),
            ("\x1b]0;Window Title\x07text", "text"),
            ("\x1b]0;Window Title\x1b\\text", "text"),
        ];
        for (input, expected) in cases {
            assert_eq!(strip_ansi(input), expected, "{input:?}");
        }
    }

    #[test]
    fn test_strip_osc_st() {
        let cases = [
            (
                "\x1b]8;;https://example.com\x1b\\Click Here\x1b]8;;\x1b\\",
                "Click Here",
            ),
            (
                "before \x1b]8;;https://github.com\x1b\\link text\x1b]8;;\x1b\\ after",
                "before link text after",
            ),
            (
                "\x1b]8;;https://a.com\x1b\\A\x1b]8;;\x1b\\ and \x1b]8;;https://b.com\x1b\\B\x1b]8;;\x1b\\",
                "A and B",
            ),
            ("plain text", "plain text"),
            (
                "\x1b[32m\x1b]8;;url\x1b\\green link\x1b]8;;\x1b\\\x1b[0m",
                "\x1b[32mgreen link\x1b[0m",
            ),
            (
                "\x1b]8;;url without terminator",
                "\x1b]8;;url without terminator",
            ),
            ("\x1b]0;Window Title\x07", "\x1b]0;Window Title\x07"),
            (
                "\x1b]0;Title\x07before\x1b]8;;https://x.com\x1b\\link\x1b]8;;\x1b\\after",
                "\x1b]0;Title\x07beforelinkafter",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(strip_osc_st(input), expected, "{input:?}");
        }
    }

    #[test]
    fn test_is_shell_command() {
        let login = ["-bash", "-zsh", "-sh", "-fish"];
        for shell in KNOWN_SHELLS.iter().copied().chain(login) {
            assert!(is_shell_command(shell), "{shell} is a shell");
        }
        for cmd in [
            "claude", "opencode", "codex", "gemini", "cursor", "droid", "sleep", "python",
        ] {
            assert!(!is_shell_command(cmd), "{cmd} is not a shell");
        }
    }

    #[test]
    fn test_format_tmux_prefix() {
        // Case is preserved: tmux returns the prefix in whatever case the user
        // wrote it, and the displayed hint should match their muscle memory.
        // An empty prefix falls back to tmux's own default.
        let cases = [
            ("C-a", "Ctrl+a"),
            ("C-b", "Ctrl+b"),
            ("C-Space", "Ctrl+Space"),
            ("C-A", "Ctrl+A"),
            ("M-x", "Alt+x"),
            ("F12", "F12"),
            ("Space", "Space"),
            ("", "Ctrl+b"),
        ];
        for (input, expected) in cases {
            assert_eq!(format_tmux_prefix(input), expected, "{input:?}");
        }
    }

    #[test]
    fn test_append_default_shell_args() {
        let mut args: Vec<String> = vec!["new-session".into()];
        append_default_shell_args(&mut args, "aoe_test", "/bin/zsh");
        assert_eq!(
            args,
            vec![
                "new-session",
                ";",
                "set-option",
                "-t",
                "aoe_test",
                "default-shell",
                "/bin/zsh",
            ]
        );
    }

    fn tmux_available() -> bool {
        crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    #[serial_test::serial]
    fn dead_probe_removes_the_original_owned_birth_without_repinning() {
        use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_dead, TmuxTestSession};
        if !tmux_available() {
            return;
        }
        let guard = TmuxTestSession::new("aoe_test_birth_to_corpse");
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", guard.name(), "sleep 60"])
            .status()
            .unwrap()
            .success());
        let pane = only_pane_id(guard.name());
        let (born, state, _) = observe_pane(guard.name(), &crate::tmux::TmuxCommandDeadline::new())
            .unwrap()
            .unwrap();
        assert_eq!(state, PaneProbe::Alive);
        let processes = crate::process::CapturedProcessTree::capture(
            born.identity
                .pane_pid
                .expect("live birth has its native process"),
        )
        .unwrap();
        assert!(crate::tmux::tmux_command()
            .args(["set-option", "-p", "-t", &pane, "remain-on-exit", "on"])
            .status()
            .unwrap()
            .success());
        processes
            .settle(std::time::Duration::from_millis(500))
            .unwrap();
        wait_for_pane_dead(&pane);
        let OwnedPaneProbe {
            state, exclusive, ..
        } = probe_owned_pane(
            guard.name(),
            &born,
            &crate::tmux::TmuxCommandDeadline::new(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(state, PaneProbe::Dead);
        assert!(exclusive);
        let (actual, state, _) =
            observe_pane(guard.name(), &crate::tmux::TmuxCommandDeadline::new())
                .unwrap()
                .unwrap();
        assert_eq!(state, PaneProbe::Dead);
        assert_eq!(born.identity.session_id, actual.identity.session_id);
        assert_eq!(born.identity.pane_id, actual.identity.pane_id);
        assert_eq!(born.server, actual.server);
        remove_owned_dead_pane(&born).unwrap();
        assert!(!crate::tmux::tmux_command()
            .args(["has-session", "-t", guard.name()])
            .status()
            .unwrap()
            .success());
    }

    #[test]
    #[serial_test::serial]
    fn dead_pane_removal_refuses_changed_ownership_and_requires_completion() {
        use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_dead, TmuxTestSession};
        if !tmux_available() {
            return;
        }
        let guard = TmuxTestSession::new("aoe_test_owned_corpse");
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", guard.name(), "sleep 60"])
            .status()
            .unwrap()
            .success());
        let pane = only_pane_id(guard.name());
        let (live, state, _) = observe_pane(guard.name(), &crate::tmux::TmuxCommandDeadline::new())
            .unwrap()
            .unwrap();
        assert_eq!(state, PaneProbe::Alive);
        let live_pid = live.identity.pane_pid.expect("a real live pane has a PID");
        let live_birth = crate::process::process_birth_identity(live_pid)
            .unwrap()
            .expect("the live pane has an actual process birth");
        let mut wrong_process = live.clone();
        assert_ne!(live_pid, std::process::id());
        wrong_process.identity.pane_pid = Some(std::process::id());
        assert!(remove_owned_pane(&wrong_process, false).is_err());
        assert_eq!(only_pane_id(guard.name()), pane);
        assert_eq!(
            crate::process::process_birth_identity(live_pid).unwrap(),
            Some(live_birth),
            "strict live authorization must not consume a different PID"
        );
        assert!(crate::tmux::tmux_command()
            .args([
                "set-option",
                "-p",
                "-t",
                &pane,
                "remain-on-exit",
                "on",
                ";",
                "respawn-pane",
                "-k",
                "-t",
                &pane,
                "exit 0"
            ])
            .status()
            .unwrap()
            .success());
        wait_for_pane_dead(&pane);
        let (corpse, state, _) =
            observe_pane(guard.name(), &crate::tmux::TmuxCommandDeadline::new())
                .unwrap()
                .unwrap();
        assert_eq!(state, PaneProbe::Dead);
        // A corpse can retain its old PID or expose no PID, depending on tmux.
        // No process handle is authorized here; PID mismatch is proved above
        // against the live state, where exact PID equality is required.
        for field in ["session", "pane", "server", "birth"] {
            let mut foreign = corpse.clone();
            match field {
                "session" => foreign.identity.session_id = "$999999999".into(),
                "pane" => foreign.identity.pane_id = "%999999999".into(),
                "server" => std::sync::Arc::make_mut(&mut foreign.server).pid = 0,
                "birth" => std::sync::Arc::make_mut(&mut foreign.server)
                    .birth
                    .start_id
                    .push('x'),
                _ => unreachable!(),
            }
            assert!(remove_owned_dead_pane(&foreign).is_err(), "{field}");
            assert_eq!(
                probe_owned_pane(
                    guard.name(),
                    &corpse,
                    &crate::tmux::TmuxCommandDeadline::new()
                )
                .unwrap()
                .unwrap()
                .state,
                PaneProbe::Dead,
                "{field} refusal must preserve the corpse"
            );
        }
        let observer = owned_probe_test_support::Observer::install(|_| {});
        owned_probe_test_support::expire_removal();
        assert!(remove_owned_dead_pane(&corpse).is_err());
        drop(observer);
        remove_owned_dead_pane(&corpse).unwrap();
        assert!(!crate::tmux::tmux_command()
            .args(["has-session", "-t", guard.name()])
            .status()
            .unwrap()
            .success());
    }

    // Serialized like every test that talks to the shared tmux server: a
    // non-serial test that kills the server's last session makes the server
    // exit, and a `#[serial]` peer whose `new-session` connects inside that
    // teardown window fails with "server exited unexpectedly" (CI flake on
    // update_status_reconciles_running_hook_to_waiting_on_claude_approval_prompt).
    #[test]
    #[serial_test::serial]
    fn kill_session_if_present_kills_or_swallows_missing() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard =
            crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_kill_if_present_alive");
        let name = guard.name();
        let spawn = crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", name, "sleep", "30"])
            .output()
            .expect("create tmux fixture");
        assert!(
            spawn.status.success(),
            "tmux fixture: {}",
            String::from_utf8_lossy(&spawn.stderr)
        );
        assert!(kill_session_if_present(name).is_ok());
        let exists = crate::tmux::tmux_command()
            .args(["has-session", "-t", name])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!exists, "session should be gone");
        assert!(
            kill_session_if_present(name).is_ok(),
            "a missing session is not an error"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn kill_session_if_present_proves_absence_on_a_live_empty_server() {
        if std::env::var_os("AOE_TEST_TMUX_EMPTY_CHILD").is_some() {
            struct PrivateServer;
            impl Drop for PrivateServer {
                fn drop(&mut self) {
                    let _ = crate::tmux::run_tmux_command_with_timeout(
                        crate::tmux::tmux_query_command().arg("kill-server"),
                    );
                }
            }
            let _server = PrivateServer;
            let started = crate::tmux::run_tmux_command_with_timeout(
                crate::tmux::tmux_query_command().args([
                    "-f",
                    "/dev/null",
                    "new-session",
                    "-d",
                    "-s",
                    "alive|proof",
                    "exec /bin/cat",
                    ";",
                    "set-option",
                    "-s",
                    "exit-empty",
                    "off",
                ]),
            )
            .unwrap();
            assert!(
                started.status.success(),
                "{}",
                String::from_utf8_lossy(&started.stderr)
            );
            kill_session_if_present("alive|proof").unwrap();
            let inventory = || {
                crate::tmux::run_tmux_command_with_timeout(
                    crate::tmux::tmux_query_command().args([
                        "list-sessions",
                        "-F",
                        "#{session_name}",
                    ]),
                )
                .unwrap()
            };
            let empty = inventory();
            assert!(empty.status.success());
            assert!(
                empty.stdout.is_empty(),
                "the private server must be live and empty"
            );
            kill_session_if_present("missing|proof").unwrap();
            assert!(
                matches!(
                    first_window_pane_ids_classified(
                        "missing|proof",
                        &crate::tmux::TmuxCommandDeadline::new(),
                        None,
                    ),
                    PaneListLookup::Missing
                ),
                "an empty server must classify the pane list as Missing"
            );
            let still_empty = inventory();
            assert!(still_empty.status.success() && still_empty.stdout.is_empty());
            assert!(
                crate::tmux::batch_pane_metadata().unwrap().is_empty(),
                "a successful empty session inventory proves no panes remain"
            );
            return;
        }
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "tmux::utils::tests::kill_session_if_present_proves_absence_on_a_live_empty_server",
                "--nocapture",
            ])
            .env("AOE_TEST_TMUX_EMPTY_CHILD", "1")
            .env("AOE_TMUX_SOCKET", root.path().join("socket"))
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"));
        let output =
            crate::process::run_with_timeout(&mut child, crate::tmux::TMUX_COMMAND_TIMEOUT * 3)
                .unwrap()
                .expect("private empty-server proof must complete");
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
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
                "present" => r"printf '$1 proof|target\n'",
                "whitespace" => r"printf '$1  proof|target \n'",
                "nonzero" => "exit 2",
                "invalid-utf8" => r"printf '\377\n'",
                "prefix" => r"printf '$1 proof|target-other\n'",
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
                    row.view = crate::session::View::Structured;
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

    /// Capture must read the title published on the agent pane.
    #[test]
    #[serial_test::serial]
    fn pane_title_reads_the_panes_published_title() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_pane_title");
        let name = guard.name();
        // Separate argv bypasses shell startup, which could overwrite the title.
        let mut args: Vec<String> = ["new-session", "-d", "-s", name, "sleep", "30"]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
        append_pane_base_index_args(&mut args, name);
        assert!(crate::tmux::tmux_command()
            .args(&args)
            .status()
            .expect("create title fixture")
            .success());
        let target = crate::tmux::test_helpers::only_pane_id(name);
        assert!(crate::tmux::tmux_command()
            .args(["select-pane", "-t", &target, "-T", "aoe-title-probe"])
            .status()
            .expect("set pane title")
            .success());
        let title = pane_title(name);
        assert_eq!(title.as_deref(), Some("aoe-title-probe"));
    }

    /// Only the delimiter `display-message` adds comes off. tmux 3.6 will not
    /// store a newline in a title (`select-pane -T` refuses one and an OSC
    /// title is sanitized), so this is locked here rather than against a live
    /// pane, which cannot produce the input.
    #[test]
    fn strip_display_delimiter_removes_only_the_delimiter() {
        assert_eq!(strip_display_delimiter("title\n"), "title");
        assert_eq!(strip_display_delimiter("title"), "title");
        assert_eq!(strip_display_delimiter(""), "");
        assert_eq!(
            strip_display_delimiter("title\n\n"),
            "title\n",
            "a newline the title itself carried must survive"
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
    fn socket_delimiters_preserve_created_owned_and_absent_pane_identity() {
        use crate::tmux::test_helpers::{wait_for_pane_dead, TmuxTestSession};

        if std::env::var_os("AOE_TEST_PIPE_SOCKET_CHILD").is_none() {
            if !crate::tmux::test_helpers::tmux_available() {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let socket = root.path().join("probe-|é.sock");
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "tmux::utils::pane_probe_tests::socket_delimiters_preserve_created_owned_and_absent_pane_identity",
                    "--nocapture",
                ])
                .env("AOE_TEST_PIPE_SOCKET_CHILD", "1")
                .env("AOE_TMUX_SOCKET", &socket)
                .env("HOME", root.path())
                .env("XDG_CONFIG_HOME", root.path().join("config"));
            let output =
                crate::process::run_with_timeout(&mut child, crate::tmux::TMUX_COMMAND_TIMEOUT * 8)
                    .unwrap();
            let _ = crate::tmux::tmux_query_command_for_socket(socket.to_str().unwrap())
                .arg("kill-server")
                .output();
            let output = output.expect("private pipe-socket test must complete");
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let socket = std::path::PathBuf::from(
            std::env::var_os(crate::tmux::TMUX_SOCKET_ENV).expect("parent supplies private socket"),
        );
        let instance =
            crate::session::Instance::new("socket-framing", root.path().to_str().unwrap());
        let session = instance.tmux_session().unwrap();
        let _pane = TmuxTestSession::from_name(session.name());
        let expected = create_observed_test_pane(&instance, root.path());
        assert_eq!(expected.server.socket, socket.to_str().unwrap());
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        assert_eq!(
            probe_owned_pane(session.name(), &expected, &deadline)
                .unwrap()
                .unwrap()
                .state,
            PaneProbe::Alive
        );
        for args in [
            vec![
                "set-option",
                "-p",
                "-t",
                expected.identity.pane_id.as_str(),
                "remain-on-exit",
                "on",
            ],
            vec!["send-keys", "-t", expected.identity.pane_id.as_str(), "C-c"],
        ] {
            assert!(crate::tmux::tmux_command()
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        wait_for_pane_dead(&expected.identity.pane_id);
        assert_eq!(
            probe_owned_pane(session.name(), &expected, &deadline)
                .unwrap()
                .unwrap()
                .state,
            PaneProbe::Dead
        );
        let keeper = crate::session::Instance::new("socket-keeper", root.path().to_str().unwrap());
        let _keeper = TmuxTestSession::from_name(keeper.tmux_session().unwrap().name());
        let keeper_observation = create_observed_test_pane(&keeper, root.path());
        assert!(crate::tmux::tmux_command()
            .args(["kill-session", "-t", &expected.identity.session_id])
            .status()
            .unwrap()
            .success());
        assert_eq!(
            probe_owned_pane(session.name(), &expected, &deadline)
                .unwrap()
                .unwrap()
                .state,
            PaneProbe::Missing
        );
        assert_eq!(
            crate::tmux::test_helpers::pane_field(
                &keeper_observation.identity.pane_id,
                "#{pane_dead}"
            ),
            "0"
        );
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
    fn dead_pane_cleanup_never_kills_a_peer_pane() {
        use crate::tmux::test_helpers::{
            pane_field, wait_for_pane_command, wait_for_pane_dead, TmuxTestSession,
        };

        if !crate::tmux::test_helpers::tmux_available() {
            return;
        }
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

    /// An empty name never reaches tmux: `:^` resolves against whatever
    /// session is current, so an unrelated live pane would answer `Alive` and
    /// a poller seeded with no name would hold its budget slot forever.
    #[test]
    fn probe_pane_rejects_an_empty_session_name() {
        assert_eq!(probe_pane(""), PaneProbe::Missing);
        assert!(!is_pane_dead(""));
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
