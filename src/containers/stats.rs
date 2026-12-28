//! Container resource sampling. A sandbox pane holds a `docker exec` client, not the agent,
//! so sandbox rows use the runtime's own accounting.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::EndpointKey;
use crate::session::SandboxPin;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ContainerStats {
    /// Percent of one core, like `docker stats`: four busy cores read 400.
    pub cpu_percent: f64,
    pub mem_used_bytes: u64,
    pub pids: usize,
}

pub type StatsMap = HashMap<String, ContainerStats>;

/// Per endpoint, since a container left on one can share its name with its replacement.
pub(crate) type EndpointStats = HashMap<EndpointKey, Arc<StatsMap>>;

/// `docker stats` takes ~2s with many sandboxes, so refreshes run off-thread on this TTL.
const STATS_TTL: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Engine {
    stats: Arc<StatsMap>,
    fetched_at: Option<Instant>,
    refreshing: bool,
}

/// Recover from poisoning: the map has no invariant a panic could break.
fn cache() -> std::sync::MutexGuard<'static, HashMap<EndpointKey, Engine>> {
    static CACHE: OnceLock<Mutex<HashMap<EndpointKey, Engine>>> = OnceLock::new();
    CACHE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One engine's running refresh. Ends on drop, also when its thread panics or never starts.
struct Refresh(EndpointKey);

impl Drop for Refresh {
    fn drop(&mut self) {
        if let Some(engine) = cache().get_mut(&self.0) {
            engine.refreshing = false;
            engine.fetched_at = Some(Instant::now());
        }
    }
}

/// Never blocks; returns each engine's last completed figures, for the sessions with these pins.
/// Every engine refreshes on its own thread, so one that does not answer delays no other.
pub(crate) fn cached_stats<'a>(
    pins: impl Iterator<Item = Option<&'a SandboxPin>>,
) -> EndpointStats {
    let pins: HashMap<EndpointKey, Option<&SandboxPin>> =
        pins.map(|pin| (super::endpoint_key(pin), pin)).collect();
    let mut stale = Vec::new();
    let figures = {
        let mut cache = cache();
        cache.retain(|key, engine| engine.refreshing || pins.contains_key(key));
        for (key, pin) in pins {
            let engine = cache.entry(key.clone()).or_default();
            if !engine.refreshing && engine.fetched_at.is_none_or(|at| at.elapsed() >= STATS_TTL) {
                engine.refreshing = true;
                stale.push((Refresh(key), pin.cloned()));
            }
        }
        (cache.iter())
            .map(|(key, engine)| (key.clone(), engine.stats.clone()))
            .collect()
    };
    for (refresh, pin) in stale {
        // One that fails to spawn drops its `refresh`, and the next TTL tries again.
        let _ = std::thread::Builder::new()
            .name("aoe-container-stats".to_string())
            .spawn(move || {
                let runtime = super::ContainerRuntime::recorded_or_configured(pin.as_ref());
                let fresh = Arc::new(super::batch_container_stats(&runtime));
                if let Some(engine) = cache().get_mut(&refresh.0) {
                    engine.stats = fresh;
                }
            });
    }
    figures
}

pub(crate) fn parse_stats_output(stdout: &str, prefix: &str) -> StatsMap {
    stdout
        .lines()
        .filter_map(parse_stats_line)
        .filter(|(name, _)| name.starts_with(prefix))
        .collect()
}

/// A restarting container reports `--`; drop the row rather than read a zero.
fn parse_stats_line(line: &str) -> Option<(String, ContainerStats)> {
    let mut parts = line.split('\t');
    let name = parts.next()?.trim();
    let cpu = parts.next()?.trim();
    let mem = parts.next()?.trim();
    let pids = parts.next()?.trim();
    if name.is_empty() {
        return None;
    }
    let cpu_percent = cpu.strip_suffix('%')?.trim().parse().ok()?;
    let mem_used_bytes = parse_size(mem.split('/').next()?)?;
    Some((
        name.to_string(),
        ContainerStats {
            cpu_percent,
            mem_used_bytes,
            pids: pids.parse().ok()?,
        },
    ))
}

/// Docker prints binary units, podman decimal ones.
fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let unit_at = text.find(|c: char| c.is_ascii_alphabetic())?;
    let (value, unit) = text.split_at(unit_at);
    let value: f64 = value.trim().parse().ok()?;
    let multiplier: f64 = match unit.trim() {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "KiB" | "kiB" => 1024.0,
        "MiB" => 1024f64.powi(2),
        "GiB" => 1024f64.powi(3),
        "TiB" => 1024f64.powi(4),
        _ => return None,
    };
    (value >= 0.0).then(|| (value * multiplier).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stats_output_keeps_only_prefixed_containers() {
        let stdout = "aoe-sandbox-a1\t1.00%\t100MiB / 20GiB\t7\n\
                      clawbolt-pg\t0.00%\t75.01MiB / 30.56GiB\t6\n\
                      not-aoe-sandbox-a2\t2.00%\t200MiB / 20GiB\t8\n";
        let map = parse_stats_output(stdout, "aoe-sandbox-");
        assert_eq!(map.keys().collect::<Vec<_>>(), ["aoe-sandbox-a1"]);
        assert_eq!(map["aoe-sandbox-a1"].pids, 7);
    }

    #[test]
    fn an_engine_that_does_not_answer_delays_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        let engine = |name: &str, script: String| {
            let home = dir.path().join(name);
            std::fs::create_dir(&home).unwrap();
            let (mut pin, _) = crate::session::test_support::fake_sandbox_pin(&home, name, 0, "");
            std::fs::write(&pin.runtime.program, format!("#!/bin/sh\n{script}\n")).unwrap();
            pin.runtime.endpoint = format!("fake://{name}");
            pin
        };
        let wait = format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done",
            release.display()
        );
        let row = "printf 'aoe-sandbox-a1\\t1.00%%\\t100MiB / 20GiB\\t7\\n'";
        let pins = [engine("dead", wait), engine("healthy", row.to_owned())];
        let [dead, healthy] = [0, 1].map(|at| super::super::endpoint_key(Some(&pins[at])));

        let deadline = Instant::now() + Duration::from_secs(4);
        let stats = loop {
            let stats = cached_stats(pins.iter().map(Some));
            if !stats[&healthy].is_empty() {
                break stats;
            }
            assert!(
                Instant::now() < deadline,
                "the healthy engine has no figures"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(cache()[&dead].refreshing, "the dead engine answered");
        assert_eq!(stats[&healthy]["aoe-sandbox-a1"].pids, 7);
        std::fs::write(release, "").unwrap();
    }
}
