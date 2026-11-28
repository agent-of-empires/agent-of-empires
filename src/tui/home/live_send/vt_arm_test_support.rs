use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::tmux::vt::VtChannel;

static ARM_COUNTER: AtomicU64 = AtomicU64::new(0);

fn gate() -> Option<PathBuf> {
    let runtime_state = PathBuf::from(std::env::var_os("AOE_E2E_RUNTIME_STATE")?);
    let gate = runtime_state.parent()?.join("vt-arm-gate");
    gate.is_dir().then_some(gate)
}

fn publish(gate: &Path, name: &str, value: impl AsRef<[u8]>) -> Option<()> {
    let tmp = gate.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, value).ok()?;
    std::fs::rename(tmp, gate.join(name)).ok()
}

pub(super) fn hold(name: &str) -> Option<(PathBuf, u64)> {
    let gate = gate()?;
    let attempt = ARM_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    publish(&gate, &format!("attempt-{attempt}-target"), name)?;
    if attempt == 1 {
        publish(&gate, "attempt-1-held", b"held")?;
        let release = gate.join("attempt-1-release");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !release.exists() {
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Some((gate, attempt))
}

pub(super) fn report(observation: Option<(PathBuf, u64)>, channel: Option<&VtChannel>) {
    let Some((gate, attempt)) = observation else {
        return;
    };
    let result = channel.map_or_else(
        || "none".to_string(),
        |channel| {
            let (input, owner) = channel.e2e_arm_result();
            format!("{} {owner}", if input { "input" } else { "output" })
        },
    );
    let _ = publish(&gate, &format!("attempt-{attempt}-result"), result);
}

pub(super) fn settled() {
    if let Some(gate) = gate() {
        let attempt = ARM_COUNTER.load(Ordering::Relaxed);
        let _ = publish(&gate, &format!("attempt-{attempt}-settled"), b"");
    }
}

pub(super) fn adopted(channel: &VtChannel) {
    if let Some(gate) = gate() {
        let (_, owner) = channel.e2e_arm_result();
        let _ = publish(&gate, "adopted-owner", owner);
    }
}
