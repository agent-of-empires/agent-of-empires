//! The home terminal: login shells on the host that belong to no Session and start in the home
//! folder. They outlive the Daemon, as every tmux session does.

use std::sync::{Mutex, MutexGuard};

use anyhow::{bail, Result};

use super::terminal_session::PairedTerminal;
use super::utils::{input_pane, name_digest, probe_pane, running_by_kind, PaneProbe};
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
    Ok(Opened {
        input_pane: input_pane(shell.name()),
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

pub fn close(index: u32) -> Result<()> {
    let _starts = lock();
    PairedTerminal::home(session_name(index)?).kill()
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

        assert!(open(1, None, false).unwrap().created);
        assert_eq!(running().unwrap(), [0, 1]);
        close(1).unwrap();
        assert_eq!(running().unwrap(), [0]);
        assert_eq!(probe_pane(second.name()), PaneProbe::Missing);
    }
}
