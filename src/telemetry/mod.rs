//! Anonymous, opt-in usage telemetry. Off by default, `DO_NOT_TRACK` always wins, sends are
//! fire-and-forget with hard timeouts, and every field is sanitized to closed allowlists.

pub mod aggregate;
pub mod consent;
pub mod events;
pub mod feature_use;
pub mod features;
pub mod form_factor;
pub mod plugins;
pub mod sanitize;
mod state;
pub mod suggestions;
pub mod usage_signals;

use std::collections::BTreeMap;
use std::time::Duration;

pub use events::{
    CliUsage, ProcessStart, StructuredInteractionCounts, Surface, UsageSnapshot, SCHEMA_VERSION,
};
pub use form_factor::WebClientFormFactor;
pub use state::{
    cli_usage_due, ensure_install_id, install_id, record_cli_command, record_cli_usage_flush,
};

use crate::session::Instance;

const SEND_TIMEOUT: Duration = Duration::from_secs(2);

const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

const DEFAULT_ENDPOINT: &str = "https://telemetry.agent-of-empires.com/v1/ingest";

/// Not authentication: it only lets the gateway drop unkeyed drive-by traffic.
const TELEMETRY_KEY: &str = "7bc5a4e45ce861662b9690a7105da988";

/// `cli_usage` is throttled to once per install per day; counts accumulate between flushes.
const CLI_USAGE_MIN_GAP: Duration = Duration::from_secs(24 * 60 * 60);

/// Bounds retries after a failed send while the daily slot stays open.
const CLI_USAGE_RETRY_GAP: Duration = Duration::from_secs(60 * 60);

/// Every command name `cli_usage` may carry. Tests in `cli` hold it to the clap definition.
pub const CLI_COMMAND_NAMES: &[&str] = &[
    "add",
    "agents",
    "init",
    "setup",
    "list",
    "ps",
    "logs",
    "log_level",
    "remove",
    "send",
    "suggest",
    "status",
    "killall",
    "daemon",
    "session",
    "group",
    "plugin",
    "profile",
    "project",
    "sandbox",
    "worktree",
    "tmux",
    "sounds",
    "theme",
    "settings",
    "cityhall",
    "telemetry",
    "mcp",
    "skill",
    "hooks",
    "serve",
    "url",
    "acp",
    "uninstall",
    "update",
    "migrate",
    "completion",
];

pub const SNAPSHOT_BASE_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

const SNAPSHOT_JITTER: Duration = Duration::from_secs(30 * 60);

/// Per-process jitter keeps a fleet that boots together from snapshotting in lockstep.
pub fn snapshot_interval() -> Duration {
    use rand::RngExt;
    let jitter_ms = rand::rng().random_range(0..SNAPSHOT_JITTER.as_millis() as u64);
    SNAPSHOT_BASE_INTERVAL + Duration::from_millis(jitter_ms)
}

pub fn do_not_track() -> bool {
    match std::env::var("DO_NOT_TRACK") {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes")
        }
        Err(_) => false,
    }
}

pub fn endpoint() -> String {
    match std::env::var("AOE_TELEMETRY_ENDPOINT") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => DEFAULT_ENDPOINT.to_string(),
    }
}

pub fn is_opted_in() -> bool {
    crate::session::get_telemetry_settings().enabled && !do_not_track()
}

fn opted_in_with(config: &crate::session::Config) -> bool {
    config.telemetry.enabled && !do_not_track()
}

fn now_rfc3339() -> String {
    crate::time::Timestamp::now().to_rfc3339()
}

const SUBSTRATES: [&str; 5] = ["scratch", "workspace", "worktree", "sandbox", "local"];

/// Precedence: scratch > workspace > worktree > sandbox > local.
fn substrate_bucket(inst: &Instance) -> &'static str {
    let has_worktree = inst.worktree_info.is_some();
    let has_workspace = inst.workspace_info.is_some();
    if inst.scratch {
        if has_worktree || has_workspace {
            tracing::debug!(
                target: "telemetry",
                has_worktree,
                has_workspace,
                "scratch session also carries worktree/workspace info; bucketing as scratch by precedence"
            );
        }
        return "scratch";
    }
    if has_workspace {
        return "workspace";
    }
    if has_worktree {
        return "worktree";
    }
    if inst.sandbox_info.as_ref().is_some_and(|s| s.enabled) {
        return "sandbox";
    }
    "local"
}

/// Reads the id and never creates one: only the Daemon does, on opt-in or for a snapshot.
pub fn build_process_start(surface: Surface) -> Option<ProcessStart> {
    if !is_opted_in() {
        return None;
    }
    let install_id = state::install_id()?;
    let (update_status, update_releases_behind) =
        crate::update::cached_version_health(env!("CARGO_PKG_VERSION"));
    Some(ProcessStart {
        schema: SCHEMA_VERSION,
        event: "process_start",
        uuid: uuid::Uuid::new_v4().to_string(),
        install_id,
        sent_at: now_rfc3339(),
        surface,
        aoe_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        data_schema_version: crate::migrations::current_schema_version(),
        update_status,
        update_releases_behind,
    })
}

struct InstanceMetrics {
    total: u32,
    trashed: u32,
    running: u32,
    idle: u32,
    error: u32,
    acp: u32,
    sandboxed: u32,
    yolo: u32,
    pinned: u32,
    snoozed: u32,
    archived: u32,
    by_agent: BTreeMap<String, u32>,
    by_model_bucket: BTreeMap<String, u32>,
    by_substrate: BTreeMap<String, u32>,
}

pub(crate) fn instance_buckets(inst: &Instance) -> (String, String) {
    let agent_src = if inst.detect_as.trim().is_empty() {
        inst.tool.as_str()
    } else {
        inst.detect_as.as_str()
    };
    let model = inst.agent_model.as_deref();
    (
        sanitize::agent_bucket(agent_src),
        sanitize::model_bucket(model).to_string(),
    )
}

fn aggregate_instances(instances: &[Instance]) -> InstanceMetrics {
    let mut by_agent: BTreeMap<String, u32> = BTreeMap::new();
    let mut by_model_bucket: BTreeMap<String, u32> = BTreeMap::new();
    let mut by_substrate: BTreeMap<String, u32> =
        SUBSTRATES.iter().map(|s| (s.to_string(), 0)).collect();
    let (mut running, mut idle, mut error, mut acp, mut sandboxed, mut yolo) =
        (0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
    let (mut pinned, mut snoozed, mut archived) = (0u32, 0u32, 0u32);
    let (mut total, mut trashed) = (0u32, 0u32);

    for inst in instances {
        // Trash is a pending delete, reported only as its own count.
        if inst.is_trashed() {
            trashed += 1;
            continue;
        }
        total += 1;

        match inst.status {
            crate::session::Status::Running => running += 1,
            crate::session::Status::Idle => idle += 1,
            crate::session::Status::Error => error += 1,
            _ => {}
        }
        let is_structured = inst.is_structured();
        if is_structured {
            acp += 1;
        }
        if inst.sandbox_info.as_ref().is_some_and(|s| s.enabled) {
            sandboxed += 1;
        }
        if inst.is_yolo_mode() {
            yolo += 1;
        }

        // Increment the pre-seeded key so drift in `substrate_bucket` fails loudly.
        *by_substrate
            .get_mut(substrate_bucket(inst))
            .expect("SUBSTRATES must contain every substrate bucket") += 1;

        let is_pinned = inst.is_pinned();
        let is_snoozed = inst.is_snoozed();
        let is_archived = inst.is_archived();
        debug_assert!(
            [is_pinned, is_snoozed, is_archived]
                .into_iter()
                .filter(|state| *state)
                .count()
                <= 1,
            "session triage states must be mutually exclusive"
        );
        if is_pinned {
            pinned += 1;
        }
        if is_snoozed {
            snoozed += 1;
        }
        if is_archived {
            archived += 1;
        }

        let (agent, model) = instance_buckets(inst);
        *by_agent.entry(agent).or_insert(0) += 1;
        *by_model_bucket.entry(model).or_insert(0) += 1;
    }

    InstanceMetrics {
        total,
        trashed,
        running,
        idle,
        error,
        acp,
        sandboxed,
        yolo,
        pinned,
        snoozed,
        archived,
        by_agent,
        by_model_bucket,
        by_substrate,
    }
}

pub fn build_usage_snapshot(
    surface: Surface,
    instances: &[Instance],
    usage_seen: BTreeMap<String, u32>,
    session_creates_since_last_snapshot: u32,
    auth_mode: Option<&str>,
    serve_mode: Option<&str>,
    acp_counts: &StructuredInteractionCounts,
) -> Option<UsageSnapshot> {
    let config = crate::session::Config::load_or_warn();
    if !opted_in_with(&config) {
        return None;
    }
    // auth_mode and serve_mode are daemon-only metadata.
    debug_assert!(
        matches!(surface, Surface::Serve) || (auth_mode.is_none() && serve_mode.is_none()),
        "auth_mode and serve_mode are serve-only fields"
    );
    let (auth_mode, serve_mode) = if matches!(surface, Surface::Serve) {
        (auth_mode, serve_mode)
    } else {
        (None, None)
    };
    let install_id = state::ensure_install_id()?;
    let mut snapshot = assemble_usage_snapshot(
        surface,
        install_id,
        &config,
        instances,
        usage_seen,
        session_creates_since_last_snapshot,
        acp_counts,
    );
    snapshot.auth_mode = auth_mode.map(str::to_string);
    snapshot.serve_mode = serve_mode.map(str::to_string);
    let (update_status, update_releases_behind) =
        crate::update::cached_version_health(env!("CARGO_PKG_VERSION"));
    snapshot.data_schema_version = crate::migrations::current_schema_version();
    snapshot.update_status = update_status;
    snapshot.update_releases_behind = update_releases_behind;
    let (plugins_by_source, plugins_active) = plugins::census(crate::plugin::registry().all());
    snapshot.plugins_by_source = plugins_by_source;
    snapshot.plugins_active = plugins_active;
    Some(snapshot)
}

fn assemble_usage_snapshot(
    surface: Surface,
    install_id: String,
    config: &crate::session::Config,
    instances: &[Instance],
    usage_seen: BTreeMap<String, u32>,
    session_creates_since_last_snapshot: u32,
    acp_counts: &StructuredInteractionCounts,
) -> UsageSnapshot {
    let features = features::active_features(config);

    let metrics = aggregate_instances(instances);

    UsageSnapshot {
        schema: SCHEMA_VERSION,
        event: "usage_snapshot",
        uuid: uuid::Uuid::new_v4().to_string(),
        install_id,
        sent_at: now_rfc3339(),
        surface,
        aoe_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        data_schema_version: 0,
        update_status: crate::update::UpdateStatus::Unknown,
        update_releases_behind: crate::update::ReleasesBehind::Unknown,
        session_total: metrics.total,
        session_running: metrics.running,
        session_idle: metrics.idle,
        session_error: metrics.error,
        session_structured: metrics.acp,
        session_sandboxed: metrics.sandboxed,
        session_yolo: metrics.yolo,
        peak_concurrent_sessions: metrics.total,
        session_pinned: metrics.pinned,
        session_snoozed: metrics.snoozed,
        session_archived: metrics.archived,
        session_trashed: metrics.trashed,
        sessions_by_agent: metrics.by_agent,
        sessions_by_model_bucket: metrics.by_model_bucket,
        sessions_by_substrate: metrics.by_substrate,
        distinct_sessions_by_agent: BTreeMap::new(),
        distinct_sessions_by_model_bucket: BTreeMap::new(),
        features,
        prefs: features::active_prefs(config),
        feature_uses: BTreeMap::new(),
        suggestion_kind_uses: BTreeMap::new(),
        usage_seen,
        web_clients_seen: BTreeMap::new(),
        structured_clients_seen: BTreeMap::new(),
        session_creates_since_last_snapshot,
        auth_mode: None,
        serve_mode: None,
        approvals_resolved: acp_counts.approvals_resolved(),
        approvals_by_decision: acp_counts.approvals_by_decision(),
        agent_switches: acp_counts.agent_switches,
        plan_mode_seen: acp_counts.plan_mode_seen,
        prompts_queued: acp_counts.prompts_queued,
        plugins_by_source: BTreeMap::new(),
        plugins_active: BTreeMap::new(),
    }
}

/// True only on a 2xx, so callers consume a signal only after confirmed delivery.
async fn post<T: serde::Serialize>(event: &T) -> bool {
    let endpoint = endpoint();
    let client = match reqwest::Client::builder()
        .user_agent(concat!("agent-of-empires/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(SEND_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(target: "telemetry", "failed to build client: {e}");
            return false;
        }
    };
    match client
        .post(&endpoint)
        .header("X-Telemetry-Key", TELEMETRY_KEY)
        .json(event)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            let ok = status.is_success();
            tracing::debug!(target: "telemetry", status = %status, ok, "telemetry send completed");
            ok
        }
        Err(e) => {
            tracing::debug!(target: "telemetry", "telemetry send failed: {e}");
            false
        }
    }
}

pub fn spawn_process_start(surface: Surface) {
    if let Some(event) = build_process_start(surface) {
        tokio::spawn(async move {
            post(&event).await;
        });
    }
}

pub fn build_cli_usage() -> Option<CliUsage> {
    if !is_opted_in() {
        return None;
    }
    let (counts, window_start) = state::cli_usage_window();
    let command_counts: BTreeMap<String, u32> = counts
        .into_iter()
        .filter(|(name, _)| CLI_COMMAND_NAMES.contains(&name.as_str()))
        .collect();
    if command_counts.is_empty() {
        return None;
    }
    let install_id = state::install_id()?;
    let window_start = window_start
        .map(|w| w.to_rfc3339())
        .unwrap_or_else(now_rfc3339);
    Some(CliUsage {
        schema: SCHEMA_VERSION,
        event: "cli_usage",
        install_id,
        sent_at: now_rfc3339(),
        surface: Surface::Cli,
        aoe_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        window_start,
        command_counts,
    })
}

/// Records only when opted in; the daily slot is claimed only after a confirmed send.
pub async fn track_cli_command(name: &str) {
    // Opt-in creates the app dir, so its absence means not opted in; never create it here.
    if !crate::session::app_dir_exists() || !is_opted_in() {
        return;
    }
    state::record_cli_command(name);
    if !cli_usage_due(CLI_USAGE_MIN_GAP, CLI_USAGE_RETRY_GAP) {
        return;
    }
    let Some(event) = build_cli_usage() else {
        return;
    };
    let confirmed = matches!(
        tokio::time::timeout(SEND_TIMEOUT, post(&event)).await,
        Ok(true)
    );
    record_cli_usage_flush(confirmed);
}

static LAST_SNAPSHOT_FP: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);

/// Excludes the per-emit `sent_at` and `uuid`.
fn snapshot_fingerprint(snapshot: &UsageSnapshot) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut probe = snapshot.clone();
    probe.sent_at = String::new();
    probe.uuid = String::new();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(&probe)
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish()
}

fn record_snapshot_fp(snapshot: &UsageSnapshot) {
    if let Ok(mut last) = LAST_SNAPSHOT_FP.lock() {
        *last = Some(snapshot_fingerprint(snapshot));
    }
}

/// Only confirmed sends are recorded, so a failed send never suppresses a retry.
fn snapshot_matches_last(snapshot: &UsageSnapshot) -> bool {
    if snapshot.carries_deltas() {
        return false;
    }
    let fp = snapshot_fingerprint(snapshot);
    match LAST_SNAPSHOT_FP.lock() {
        Ok(last) => *last == Some(fp),
        Err(_) => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    Sent,
    Deduped,
    Failed,
}

pub async fn send_snapshot(snapshot: UsageSnapshot) -> bool {
    let confirmed = matches!(
        tokio::time::timeout(SEND_TIMEOUT, post(&snapshot)).await,
        Ok(true)
    );
    if confirmed {
        record_snapshot_fp(&snapshot);
    }
    confirmed
}

pub async fn flush_snapshot_if_changed(snapshot: UsageSnapshot) -> SendOutcome {
    if snapshot_matches_last(&snapshot) {
        tracing::debug!(target: "telemetry", "exit snapshot unchanged since last confirmed emit; skipping duplicate");
        return SendOutcome::Deduped;
    }
    if send_snapshot(snapshot).await {
        SendOutcome::Sent
    } else {
        SendOutcome::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support::EnvGuard;
    use crate::session::Instance;
    use serial_test::serial;

    #[test]
    #[serial]
    fn do_not_track_recognises_affirmative_values_and_blocks_snapshots() {
        let _env = EnvGuard::unset(&["DO_NOT_TRACK"]);
        for v in ["1", "true", "TRUE", "yes", "Yes"] {
            let _value = EnvGuard::set(&[("DO_NOT_TRACK", v)]);
            assert!(do_not_track(), "{v} should suppress");
        }
        for v in ["0", "false", "no", ""] {
            let _value = EnvGuard::set(&[("DO_NOT_TRACK", v)]);
            assert!(!do_not_track(), "{v} should not suppress");
        }
        assert!(!do_not_track());

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| c.telemetry.enabled = true).unwrap();
        let build = || {
            build_usage_snapshot(
                Surface::Tui,
                &[Instance::new("s", "/tmp/p")],
                usage_signals::zeroed(),
                0,
                None,
                None,
                &StructuredInteractionCounts::default(),
            )
        };
        assert!(build().is_some(), "an opted-in install builds a snapshot");
        let _opt_out = EnvGuard::set(&[("DO_NOT_TRACK", "1")]);
        assert!(
            build().is_none(),
            "DO_NOT_TRACK must veto an opted-in install"
        );
    }
}
