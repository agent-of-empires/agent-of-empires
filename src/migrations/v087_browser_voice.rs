//! Migration v087: schema step for `sound.browser_voice`, which older builds
//! ignore on load and drop on save. Nothing is rewritten; the version step
//! makes an older build refuse to start instead.

use anyhow::Result;
use tracing::info;

pub fn run() -> Result<()> {
    info!(target: "migrations", "v087: schema step for sound.browser_voice, nothing to rewrite");
    Ok(())
}
