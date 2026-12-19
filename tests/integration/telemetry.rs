//! Opt-in telemetry (#1762). Every test mutates process-global env to redirect
//! the app dir, so all are `#[serial]` against a fresh `TempDir`.

use agent_of_empires::session::{update_config, Instance};
use agent_of_empires::telemetry::usage_signals;
use agent_of_empires::telemetry::{self, Surface, UsageSnapshot};
use agent_of_empires::update::{ReleasesBehind, UpdateStatus};
use serial_test::serial;
use std::time::Duration;

/// Redirect the app dir at a temp location, clear `DO_NOT_TRACK`, and point the
/// endpoint at the discard port so nothing reaches production.
/// Keep the guard alive for the test's duration.
fn isolate() -> crate::common::TestHome {
    let mut home = crate::common::setup_temp_home();
    home.env = home.env.and_set("DO_NOT_TRACK", "");
    home.env = home
        .env
        .and_set("AOE_TELEMETRY_ENDPOINT", "http://127.0.0.1:9/ingest");
    std::env::remove_var("DO_NOT_TRACK");
    home
}

/// `isolate` plus an opt-in, which is what most stories start from.
fn opted_in() -> crate::common::TestHome {
    let home = isolate();
    telemetry::consent::set_consent(true).expect("save consent");
    home
}

/// `build_usage_snapshot` with the arguments only a few tests vary.
fn build(
    surface: Surface,
    instances: &[Instance],
    signals: std::collections::BTreeMap<String, u32>,
    creates: u32,
    modes: (Option<&str>, Option<&str>),
    counts: &telemetry::StructuredInteractionCounts,
) -> Option<UsageSnapshot> {
    telemetry::build_usage_snapshot(
        surface, instances, signals, creates, modes.0, modes.1, counts,
    )
}

fn build_snapshot(surface: Surface, instances: &[Instance]) -> UsageSnapshot {
    build(
        surface,
        instances,
        usage_signals::zeroed(),
        0,
        (None, None),
        &telemetry::StructuredInteractionCounts::default(),
    )
    .expect("snapshot built when opted in")
}

/// Synthetic update-check cache so the version-health classifiers have
/// deterministic input. `releases` is newest-first, as the updater stores it.
fn write_update_cache(latest: &str, releases: &[&str]) {
    let dir = agent_of_empires::session::get_app_dir().expect("app dir");
    let releases_json: Vec<_> = releases
        .iter()
        .map(|v| serde_json::json!({ "version": v, "body": "", "published_at": null }))
        .collect();
    let cache = serde_json::json!({
        "checked_at": "2026-06-03T00:00:00Z",
        "latest_version": latest,
        "releases": releases_json,
    });
    std::fs::write(
        dir.join("update_cache.json"),
        serde_json::to_string(&cache).expect("serialize cache"),
    )
    .expect("write update cache");
}

/// The opt-in lifecycle. Default-off holds even with an update cache and
/// deployment modes in play: no opt-in, no install id, and no event (so no
/// uuid) is ever built. Opting in generates an id and lets events build;
/// opting back out deletes the id. `DO_NOT_TRACK` is absolute: with the config
/// flag on, nothing is opted in, no id is generated, and no events build.
#[test]
#[serial]
fn opt_in_lifecycle_and_do_not_track() {
    let _tmp = isolate();
    write_update_cache("9999.0.0", &["9999.0.0", "9998.0.0"]);

    assert!(!telemetry::is_opted_in());
    assert_eq!(telemetry::install_id(), None);
    assert!(telemetry::build_process_start(Surface::Cli).is_none());
    assert!(telemetry::build_cli_usage().is_none());
    assert!(build(
        Surface::Serve,
        &[],
        usage_signals::zeroed(),
        0,
        (Some("none"), Some("tunnel")),
        &telemetry::StructuredInteractionCounts::default(),
    )
    .is_none());

    telemetry::consent::set_consent(true).expect("save consent");
    assert!(telemetry::is_opted_in());
    let id = telemetry::install_id().expect("id generated on opt-in");
    assert!(!id.is_empty());
    let event = telemetry::build_process_start(Surface::Tui).expect("event built when opted in");
    assert_eq!(event.surface, Surface::Tui);
    assert_eq!(event.event, "process_start");
    assert_eq!(event.install_id, id);

    telemetry::consent::set_consent(false).expect("save consent");
    assert!(!telemetry::is_opted_in());
    assert_eq!(telemetry::install_id(), None);
    assert!(telemetry::build_process_start(Surface::Tui).is_none());

    update_config(|config| config.telemetry.enabled = true).expect("save config");
    unsafe { std::env::set_var("DO_NOT_TRACK", "1") };
    assert!(telemetry::do_not_track());
    assert!(!telemetry::is_opted_in());
    telemetry::consent::set_consent(true).expect("save consent");
    assert_eq!(telemetry::install_id(), None, "suppressed: no id");
    assert!(telemetry::build_process_start(Surface::Cli).is_none());
    unsafe { std::env::remove_var("DO_NOT_TRACK") };
}

/// `aoe telemetry disable` as the first command after an upgrade migrates
/// before it rewrites config.toml, so a legacy key a pending migration carries
/// (here v034's keep-forever `trash_retention_days = 0`) is not dropped.
#[test]
#[serial]
fn telemetry_toggle_migrates_before_rewriting_config() {
    let _tmp = isolate();
    let app = agent_of_empires::session::get_app_dir().expect("app dir");
    std::fs::write(app.join(".schema_version"), "33").expect("write version");
    std::fs::write(
        app.join("config.toml"),
        "[session]\ntrash_retention_days = 0\n",
    )
    .expect("write config");

    let aoe = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_aoe"))
            .args(args)
            .output()
            .expect("run aoe")
    };
    let output = aoe(&["telemetry", "disable"]);
    // The command auto-started a Daemon on this isolated home.
    let stopped = aoe(&["serve", "--stop"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stopped.status.success());

    let config: toml::Table = std::fs::read_to_string(app.join("config.toml"))
        .expect("read config")
        .parse()
        .expect("parse config");
    assert_eq!(
        config["session"]["trash_retention_minutes"].as_integer(),
        Some(0)
    );
    assert_eq!(config["telemetry"]["enabled"].as_bool(), Some(false));
}

/// The snapshot payload carries only allowlisted buckets: a custom agent
/// command and project path collapse to `custom`, never the raw strings.
#[test]
#[serial]
fn snapshot_buckets_are_sanitized() {
    let _tmp = opted_in();
    let mut custom = Instance::new("secret-session", "/home/me/secret-project");
    custom.tool = "/usr/local/bin/my-internal-agent".to_string();
    custom.detect_as = String::new();

    let snapshot = build_snapshot(Surface::Tui, &[custom, Instance::new("c", "/p")]);
    let serialized = serde_json::to_string(&snapshot).expect("serialize");
    for raw in ["my-internal-agent", "secret-project", "secret-session"] {
        assert!(!serialized.contains(raw), "{raw} leaked: {serialized}");
    }
    // The TUI surface has no serve deployment mode, so those fields are omitted.
    assert!(snapshot.auth_mode.is_none());
    assert!(snapshot.serve_mode.is_none());
    assert!(!serialized.contains("auth_mode"));
    assert!(!serialized.contains("serve_mode"));

    assert_eq!(snapshot.sessions_by_agent.get("custom"), Some(&1));
    assert_eq!(snapshot.sessions_by_agent.get("claude"), Some(&1));
    assert_eq!(snapshot.session_total, 2);

    // The base builder leaves the serve-window fields at their defaults; only
    // `aoe serve` overrides them from its aggregator.
    assert_eq!(snapshot.peak_concurrent_sessions, 2);
    assert!(snapshot.distinct_sessions_by_agent.is_empty());
    assert!(snapshot.distinct_sessions_by_model_bucket.is_empty());

    for key in ["worktree", "sandbox", "auto_update"] {
        assert!(
            snapshot.features.contains_key(key),
            "features map missing allowlisted key `{key}`"
        );
    }
}

/// #1879: for a not-opted-in install the per-command tracker is a true no-op,
/// checked before any config read since reading the config materializes the
/// app dir (`track_cli_command` short-circuits on its `app_dir_exists` gate).
/// Once opted in, `cli_usage` reports the full mix of allowlisted command
/// names with repeats, drops anything outside the clap vocabulary (so a
/// hand-edited state file cannot smuggle strings onto the wire), and resets on
/// a confirmed flush.
#[test]
#[serial]
fn cli_usage_records_allowlisted_subcommands_only_when_opted_in() {
    let _tmp = isolate();
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(telemetry::track_cli_command("add"));
    assert!(
        !agent_of_empires::session::app_dir_exists(),
        "tracking must not create the app dir when not opted in"
    );
    assert!(!telemetry::is_opted_in());
    assert!(telemetry::build_cli_usage().is_none());

    telemetry::consent::set_consent(true).expect("save consent");
    telemetry::record_cli_command("add");
    telemetry::record_cli_command("session");
    telemetry::record_cli_command("add");
    telemetry::record_cli_command("/home/me/secret-project");

    let event = telemetry::build_cli_usage().expect("event built when opted in with counts");
    assert_eq!(event.event, "cli_usage");
    assert_eq!(event.surface, Surface::Cli);
    assert_eq!(event.command_counts.get("add"), Some(&2));
    assert_eq!(event.command_counts.get("session"), Some(&1));
    assert_eq!(event.command_counts.len(), 2);
    assert!(!event.window_start.is_empty());
    for key in event.command_counts.keys() {
        assert!(
            telemetry::CLI_COMMAND_NAMES.contains(&key.as_str()),
            "non-allowlisted key `{key}` leaked into command_counts"
        );
    }
    assert!(!serde_json::to_string(&event)
        .expect("serialize")
        .contains("secret-project"));

    telemetry::record_cli_usage_flush(true);
    assert!(
        telemetry::build_cli_usage().is_none(),
        "counts must reset after a confirmed flush"
    );
}

/// A dead endpoint must never block the CLI: the per-invocation recorder plus
/// flush is bounded.
#[test]
#[serial]
fn unreachable_endpoint_never_blocks() {
    let _tmp = opted_in();
    // Nothing listens on the discard port; the bound is what guarantees this.
    unsafe { std::env::set_var("AOE_TELEMETRY_ENDPOINT", "http://127.0.0.1:9/ingest") };

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let start = std::time::Instant::now();
    rt.block_on(telemetry::track_cli_command("add"));
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "track_cli_command blocked for {elapsed:?}; must be bounded"
    );

    unsafe { std::env::remove_var("AOE_TELEMETRY_ENDPOINT") };
}

/// #1887: events carry the data-schema version and coarse version-health
/// buckets derived from the cached update check. With no cache the staleness is
/// Unknown (never a false "current"), and the cached version string itself
/// never reaches the wire.
#[test]
#[serial]
fn version_health_reports_coarse_buckets_only() {
    let _tmp = opted_in();
    let event = telemetry::build_process_start(Surface::Cli).expect("event built when opted in");
    assert_eq!(
        event.data_schema_version,
        agent_of_empires::migrations::current_schema_version()
    );
    assert_eq!(event.update_status, UpdateStatus::Unknown);
    assert_eq!(event.update_releases_behind, ReleasesBehind::Unknown);

    // Two cached releases newer than any plausible build.
    let secret_latest = "9999.1234.5678";
    write_update_cache(secret_latest, &[secret_latest, "9998.0.0"]);
    let snapshot = build_snapshot(Surface::Serve, &[]);
    assert_eq!(snapshot.update_status, UpdateStatus::MajorBehind);
    assert_eq!(
        snapshot.update_releases_behind,
        ReleasesBehind::SeveralBehind
    );
    let event = telemetry::build_process_start(Surface::Cli).expect("event built when opted in");
    assert_eq!(event.update_status, UpdateStatus::MajorBehind);
    assert_eq!(event.update_releases_behind, ReleasesBehind::SeveralBehind);

    for serialized in [
        serde_json::to_string(&snapshot).expect("serialize snapshot"),
        serde_json::to_string(&event).expect("serialize process_start"),
    ] {
        assert!(
            !serialized.contains(secret_latest) && !serialized.contains("1234.5678"),
            "the cached version leaked into the payload: {serialized}"
        );
        assert!(
            serialized.contains("major_behind"),
            "only the coarse bucket leaves the client: {serialized}"
        );
    }

    write_update_cache("9999.0.0", &["9999.0.0"]);
    assert_eq!(
        build_snapshot(Surface::Serve, &[]).update_releases_behind,
        ReleasesBehind::OneBehind
    );
}

/// A settings save that turns telemetry on goes through the consent writer, so it replaces
/// an id a failed opt-out left behind instead of reviving it.
#[tokio::test]
#[serial]
async fn a_settings_opt_in_replaces_a_retained_install_id() {
    use agent_of_empires::server::test_support::{build_router_for_test, build_test_app_state};
    use tower::ServiceExt;
    let _tmp = isolate();
    telemetry::consent::set_consent(true).expect("save consent");
    let retained = telemetry::install_id().expect("opted in");
    // The opt-out saved, but its delete failed and left the id behind.
    update_config(|config| config.telemetry.enabled = false).expect("save config");

    let app = build_router_for_test(build_test_app_state(Vec::new()));
    let mut request = axum::http::Request::builder()
        .method("PATCH")
        .uri("/api/settings?layer=machine")
        .header("host", "127.0.0.1")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::json!({"telemetry": {"enabled": true}}).to_string(),
        ))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.1:5555".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);

    assert!(telemetry::is_opted_in());
    let fresh = telemetry::install_id().expect("opted in");
    assert_ne!(fresh, retained, "the settings save revived the retained id");
    telemetry::consent::set_consent(false).expect("save consent");
}
