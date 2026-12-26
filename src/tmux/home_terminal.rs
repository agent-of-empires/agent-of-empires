//! The home terminal: login shells on the host that belong to no Session and start in the home
//! folder. They outlive the Daemon, as every tmux session does.

use std::sync::{Mutex, MutexGuard};

use anyhow::{bail, Result};

use super::terminal_session::PairedTerminal;
use super::utils::{input_pane, name_digest, pane_ended, probe_pane, running_by_kind, PaneProbe};
use super::{SessionKind, HOME_TERMINAL_PREFIX};
use crate::session::{LegacyToolObservation, PaneNotRunning};

/// Keeps two Clients from both replacing one ended shell.
static STARTS: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    STARTS.lock().unwrap_or_else(|error| error.into_inner())
}

/// Names the app dir, because Daemons of two app dirs can share one tmux server.
fn name_prefix() -> Result<String> {
    let app_dir = crate::session::get_app_dir()?;
    Ok(format!(
        "{HOME_TERMINAL_PREFIX}{}_",
        name_digest(&[&app_dir.to_string_lossy()], 8)
    ))
}

/// The tmux session of shell `index`; 0 is the one the TUI shares with the dashboard.
pub fn session_name(index: u32) -> Result<String> {
    Ok(format!("{}{index}", name_prefix()?))
}

pub struct Opened {
    pub tmux_session: String,
    pub created: bool,
    /// The pane to type into, unless the shell ended at once.
    pub input_pane: Option<LegacyToolObservation>,
}

/// Shell `index`, started if it isn't running. With `only_if_running` nothing starts, and an ended
/// shell is a [`PaneNotRunning`].
pub fn open(index: u32, size: Option<(u16, u16)>, only_if_running: bool) -> Result<Opened> {
    let _starts = lock();
    let shell = PairedTerminal::home(session_name(index)?);
    let created = match probe_pane(shell.name()) {
        PaneProbe::Alive => false,
        PaneProbe::Unknown => bail!("tmux did not answer"),
        _ if only_if_running => return Err(PaneNotRunning.into()),
        ended => {
            if ended != PaneProbe::Missing {
                shell.kill()?;
            }
            let home = dirs::home_dir().unwrap_or_else(|| "/".into());
            let profile = crate::session::config::effective_profile("");
            shell.create_with_size(&home.to_string_lossy(), None, size, &profile)?;
            true
        }
    };
    let input_pane = input_pane(shell.name());
    if input_pane.is_none() {
        if !pane_ended(shell.name()) {
            if created {
                // No Client could name this shell to end it.
                let _ = shell.kill();
            }
            bail!("tmux did not answer");
        }
        if only_if_running {
            return Err(PaneNotRunning.into());
        }
    }
    Ok(Opened {
        input_pane,
        tmux_session: shell.name().to_owned(),
        created,
    })
}

/// The indices of the running shells, in order.
pub fn running() -> Result<Vec<u32>> {
    let prefix = name_prefix()?;
    let shells = running_by_kind(SessionKind::HomeTerminal, &prefix)?.unwrap_or_default();
    let mut indices: Vec<u32> = shells
        .iter()
        .filter(|(_, ended)| !**ended)
        .filter_map(|(name, _)| name.strip_prefix(&prefix)?.parse().ok())
        .collect();
    indices.sort_unstable();
    Ok(indices)
}

/// The tmux session of shell `index` while it is the one in `pane`, not a later one.
pub fn find(index: u32, pane: &LegacyToolObservation) -> Result<Option<String>> {
    let name = session_name(index)?;
    let current = input_pane(&name);
    anyhow::ensure!(
        current.is_some() || pane_ended(&name),
        "tmux did not answer"
    );
    Ok((current.as_ref() == Some(pane)).then_some(name))
}

/// Ends shell `index` if it still is the one in `pane`. A later shell with its number stays.
pub fn close(index: u32, pane: &LegacyToolObservation) -> Result<()> {
    let _starts = lock();
    match find(index, pane)? {
        Some(name) => PairedTerminal::home(name).kill(),
        None => Ok(()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tmux::test_helpers::{require_tmux, TmuxTestSession};

    #[test]
    #[serial_test::serial]
    fn a_shell_starts_at_home_is_shared_and_ends_when_closed() {
        require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let [first, second] = [0, 1].map(|index| {
            let name = session_name(index).unwrap();
            TmuxTestSession::from_name(name)
        });
        assert!(open(0, None, true)
            .err()
            .is_some_and(|error| error.is::<PaneNotRunning>()));

        let started = open(0, Some((80, 24)), false).unwrap();
        assert!(started.created && started.input_pane.is_some());
        assert_eq!(started.tmux_session, first.name());
        let path = ["display-message", "-p", "-t", first.name()];
        let path = crate::tmux::tmux_command()
            .args(path)
            .arg("#{session_path}")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&path.stdout).trim(),
            dirs::home_dir().unwrap().to_string_lossy()
        );

        let again = open(0, None, false).unwrap();
        assert!(!again.created);
        assert_eq!(again.input_pane, started.input_pane);

        let ended = open(1, None, false).unwrap().input_pane.unwrap();
        assert_eq!(running().unwrap(), [0, 1]);
        close(1, &ended).unwrap();
        assert_eq!(running().unwrap(), [0]);
        let reused = open(1, None, false).unwrap().input_pane.unwrap();
        assert_eq!(find(1, &ended).unwrap(), None);
        assert_eq!(find(1, &reused).unwrap().as_deref(), Some(second.name()));
        close(1, &ended).unwrap();
        assert_eq!(running().unwrap(), [0, 1]);
        close(1, &reused).unwrap();
        assert_eq!(probe_pane(second.name()), PaneProbe::Missing);
    }

    /// Without its pane no Client could end the shell, and would take it for an ended one.
    #[test]
    #[serial_test::serial]
    fn a_start_that_cannot_name_its_pane_fails_and_leaves_no_shell() {
        require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let _shell = TmuxTestSession::from_name(session_name(1).unwrap());
        // A tmux that fails only when asked for the pane's identity.
        let bin = tempfile::tempdir().unwrap();
        let shim = bin.path().join("tmux");
        let tmux = which::which("tmux").unwrap();
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *pane_start_command*) exit 1;; esac\nexec '{}' \"$@\"\n",
            tmux.display()
        );
        std::fs::write(&shim, script).unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&shim, executable).unwrap();
        let mut path = std::ffi::OsString::from(bin.path());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap());
        let _path = crate::session::test_support::EnvGuard::set(&[("PATH", path)]);

        assert!(open(1, None, false).is_err());
        assert!(running().unwrap().is_empty());
    }
}
