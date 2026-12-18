//! Whether this process runs tests, so that core keeps off the real tmux server, systemd, live
//! container mounts and hook commands, and waits less. On in core's own test build; a test binary
//! of another crate turns it on with [`enable`]. Nothing in a release build calls it.

use std::sync::atomic::{AtomicBool, Ordering};

static ON: AtomicBool = AtomicBool::new(cfg!(test));

pub(crate) fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Turns test mode on for the rest of the process. Call it before anything reaches tmux: the
/// socket is chosen once, at the first tmux command.
#[doc(hidden)]
pub fn enable() {
    ON.store(true, Ordering::Relaxed);
}
