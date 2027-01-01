//! Integration tests for the migration pipeline: execution, versioning, and idempotency.

use agent_of_empires::acp::event_store::EventStore;
use agent_of_empires::migrations;
use agent_of_empires::session::{self, Instance};
use anyhow::Result;
use serde_json::{json, Value};
use serial_test::serial;
use std::fs;
use std::path::Path;

use crate::common::{hermetic_home, EnvGuard};

/// Runs the whole pipeline with a `docker` on the ambient PATH that records any call.
#[cfg(unix)]
#[test]
#[serial]
fn pipeline_never_runs_the_ambient_docker() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let ambient = tempfile::tempdir()?;
    let called = ambient.path().join("called");
    let script = ambient.path().join("docker");
    fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", called.display()),
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    let mut path = EnvGuard::new(&["PATH"]);
    let mut dirs = vec![ambient.path().to_path_buf()];
    dirs.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    path.set("PATH", std::env::join_paths(dirs)?);

    let _temp = hermetic_home();
    agent_of_empires::migrations::run_migrations()?;

    assert!(!called.exists(), "the pipeline reached the ambient docker");
    Ok(())
}

#[test]
#[serial]
fn post_v029_migrations_run_together_before_version_advances() -> Result<()> {
    let _temp = hermetic_home();
    let app = agent_of_empires::session::get_app_dir()?;
    let profile = agent_of_empires::session::get_profile_dir("work")?.join("config.toml");
    let sessions = profile.with_file_name("sessions.json");
    fs::write(app.join(".schema_version"), "29")?;
    fs::write(app.join("config.toml"), "default_profile = 'work'\n")?;
    fs::write(&profile, "[invalid")?;

    fs::write(
        &sessions,
        r#"[{"agent_session_id":"legacy","retroactive_capture_excludes":["excluded"]}]"#,
    )?;
    assert!(agent_of_empires::migrations::run_migrations().is_err());
    assert_eq!(fs::read_to_string(app.join(".schema_version"))?, "29");
    assert_eq!(fs::read_to_string(&profile)?, "[invalid");

    fs::write(&profile, "[theme]\nname = 'dracula'\n[session]\nconfirm_before_quit = false\ndefault_tool = 'codex'\n")?;
    agent_of_empires::migrations::run_migrations()?;
    let global = agent_of_empires::session::Config::load()?;
    assert_eq!(global.theme.name, "dracula");
    assert!(!global.session.confirm_before_quit);
    let effective = agent_of_empires::session::resolve_config("work")?;
    assert_eq!(effective.theme.name, "dracula");
    assert!(!effective.session.confirm_before_quit);
    assert_eq!(effective.session.default_tool.as_deref(), Some("codex"));
    let saved: toml::Table = fs::read_to_string(&profile)?.parse()?;
    assert!(!saved.contains_key("theme"));
    let rows: serde_json::Value = serde_json::from_str(&fs::read_to_string(&sessions)?)?;
    assert_eq!(rows[0]["agent_session_binding"]["session_id"], "legacy");
    assert_eq!(
        rows[0]["retroactive_capture_excludes"][0]["session_id"],
        "excluded"
    );
    assert_eq!(saved["session"].as_table().unwrap().len(), 1);
    assert_eq!(
        fs::read_to_string(app.join(".schema_version"))?.parse::<u32>()?,
        agent_of_empires::migrations::current_schema_version()
    );
    Ok(())
}

fn handoff_row(decision: Option<bool>) -> Result<Value> {
    let instance = Instance::new("pending", "/tmp/repo");
    let mut handoff = json!({
        "id": "67e55044-10b1-426f-9247-bb680e5fe0c8",
        "profile": "work",
        "profile_identity": [1, 2],
        "generation": 1,
        "target_generation": 1,
        "stage": "retirement_pending",
        "context": {"mode": "discard"},
        "source_event_seq": 0,
        "source_conversation": instance.conversation_state(),
        "runner": {"state": "unresolved", "error": "retained original authority"},
        "outcome": "fresh",
        "launch_required": true,
        "launch_started": false,
    });
    if let Some(decision) = decision {
        handoff["preserve_native_history"] = json!(decision);
    }
    let mut row = serde_json::to_value(instance)?;
    row["terminal_handoff"] = handoff;
    row["acp_session_id"] = json!("failed");
    row["resume_probe_failed_sid"] = json!("failed");
    Ok(row)
}

fn purge_snapshot(row: &str) -> String {
    format!(r#"{{"version":3,"owners":[{{"request":{{"instance":{row}}}}}]}}"#)
}

#[test]
#[serial]
fn shipped_handoff_upgrade_runs_before_provider_outcomes() -> Result<()> {
    let _home = hermetic_home();
    let app = session::get_app_dir()?;
    let sessions = session::get_profile_dir("work")?.join("sessions.json");
    let journal = app.join(session::purge_owners::FILE_NAME);
    let marker = app.join(".schema_version");
    let db = app.join("acp_events.db");
    drop(EventStore::open(&db, 500, Default::default())?);
    let conn = rusqlite::Connection::open(db)?;
    conn.execute_batch("DROP TABLE acp_provider_switch_outcomes")?;

    let mut expected = handoff_row(None)?;
    let fields = expected.as_object_mut().unwrap();
    _ = fields.remove("runtime");
    _ = fields.insert("view".into(), json!("structured"));
    fs::write(&sessions, serde_json::to_vec(&[&expected])?)?;
    fs::write(&journal, purge_snapshot(&serde_json::to_string(&expected)?))?;
    fs::write(&marker, "92")?;

    migrations::run_migrations()?;

    _ = expected.as_object_mut().unwrap().remove("view");
    expected["runtime"] = json!("structured");
    expected["terminal_handoff"]["preserve_native_history"] = json!(true);
    let rows = fs::read(&sessions)?;
    let frozen = fs::read(&journal)?;
    assert_eq!(serde_json::from_slice::<Value>(&rows)?, json!([expected]));
    assert_eq!(
        serde_json::from_slice::<Value>(&frozen)?["owners"][0]["request"]["instance"],
        expected
    );
    assert_eq!(fs::read_to_string(&marker)?, "95");
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM acp_provider_switch_outcomes",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        count, 0,
        "historical data must not acquire provider-switch outcomes"
    );

    migrations::run_migrations()?;
    assert_eq!(fs::read(&sessions)?, rows);
    assert_eq!(fs::read(&journal)?, frozen);
    Ok(())
}

#[test]
#[serial]
fn version_94_with_explicit_handoff_decisions_upgrades_with_or_without_preview_ledger() -> Result<()>
{
    for preview in [false, true] {
        let _home = hermetic_home();
        let app = session::get_app_dir()?;
        let db = app.join("acp_events.db");
        drop(EventStore::open(&db, 500, Default::default())?);
        let conn = rusqlite::Connection::open(db)?;
        if !preview {
            conn.execute_batch("DROP TABLE acp_provider_switch_outcomes")?;
        }
        let sessions = session::get_profile_dir("work")?.join("sessions.json");
        let journal = app.join(session::purge_owners::FILE_NAME);
        let marker = app.join(".schema_version");
        let live = serde_json::to_vec_pretty(&[handoff_row(Some(false))?])?;
        let frozen = purge_snapshot(&serde_json::to_string(&handoff_row(Some(true))?)?);
        fs::write(&sessions, &live)?;
        fs::write(&journal, &frozen)?;
        fs::write(&marker, "94")?;

        for _ in 0..2 {
            migrations::run_migrations()?;
            assert_eq!(fs::read_to_string(&marker)?, "95");
            assert_eq!(fs::read(&sessions)?, live);
            assert_eq!(fs::read_to_string(&journal)?, frozen);
            let count: i64 = conn.query_row(
                "SELECT count(*) FROM acp_provider_switch_outcomes",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(count, 0);
        }
    }
    Ok(())
}

#[test]
#[serial]
fn version_94_refuses_ambiguous_live_or_frozen_handoff_before_any_rewrite() -> Result<()> {
    for in_journal in [false, true] {
        let _home = hermetic_home();
        let app = session::get_app_dir()?;
        let db = app.join("acp_events.db");
        drop(EventStore::open(&db, 500, Default::default())?);
        let sessions = session::get_profile_dir("work")?.join("sessions.json");
        let journal = app.join(session::purge_owners::FILE_NAME);
        let marker = app.join(".schema_version");
        let mut valid = handoff_row(Some(true))?;
        // If a recovery writer ran first, this leftover legacy key would be renamed.
        valid["view"] = json!("structured");
        let mut bad_generation = valid.clone();
        bad_generation["terminal_handoff"]["target_generation"] = json!(2);
        let bad_generation = serde_json::to_string(&bad_generation)?;
        let valid = serde_json::to_string(&valid)?;
        let missing = serde_json::to_string(&handoff_row(None)?)?;
        let malformed = valid.replace(
            r#""preserve_native_history":true"#,
            r#""preserve_native_history":null"#,
        );
        let duplicate = valid.replace(
            r#""preserve_native_history":true"#,
            r#""preserve_native_history":true,"preserve_native_histor\u0079":false"#,
        );
        for (invalid, cause) in [
            (&missing, "valid explicit preserve_native_history decision"),
            (
                &malformed,
                "valid explicit preserve_native_history decision",
            ),
            (&duplicate, "duplicate object key"),
            (
                &bad_generation,
                "target generation exceeds ownership generation",
            ),
        ] {
            let (live, frozen) = if in_journal {
                (&valid, invalid)
            } else {
                (invalid, &valid)
            };
            let live = format!("[{live}]");
            let frozen = purge_snapshot(frozen);
            fs::write(&sessions, &live)?;
            fs::write(&journal, &frozen)?;
            fs::write(&marker, "94\n")?;
            let db_before = fs::read(&db)?;

            for announce in [false, true] {
                let result = if announce {
                    migrations::run_migrations_announced(None)
                } else {
                    migrations::run_migrations()
                };
                let error = format!("{:#}", result.unwrap_err());
                let path = if in_journal { &journal } else { &sessions };
                assert!(
                    error.contains(cause) && error.contains(path.to_str().unwrap()),
                    "{error}"
                );
                assert_eq!(fs::read_to_string(&marker)?, "94\n");
                assert_eq!(fs::read_to_string(&sessions)?, live);
                assert_eq!(fs::read_to_string(&journal)?, frozen);
                assert_eq!(fs::read(&db)?, db_before);
            }
        }
    }
    Ok(())
}

/// Copies `from` into `to` with the modes v1.26.0 wrote, which git does not keep:
/// owner-only files and an owner-only `daemon` directory.
#[cfg(unix)]
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            fs::create_dir_all(&target)?;
            if entry.file_name() == "daemon" {
                fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
            }
            copy_tree(&entry.path(), &target)?;
        } else if entry.file_name() != "README.md" {
            fs::copy(entry.path(), &target)?;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

const STRUCTURED_SESSION: &str = "0126000000000007";

/// Every typed view of the app dir a client reads, as JSON for comparison.
fn load_app_dir(app: &Path) -> Result<serde_json::Value> {
    use agent_of_empires::session::config::AppStateConfig;
    use agent_of_empires::session::{Config, Storage};
    let mut profiles = serde_json::Map::new();
    for profile in ["default", "work"] {
        let (rows, groups) = Storage::new_unwatched(profile)?.load_with_groups()?;
        profiles.insert(profile.into(), json!({"rows": rows, "groups": groups}));
    }
    let store = EventStore::open(&app.join("acp_events.db"), 500, Default::default())?;
    let events: Vec<_> = store
        .replay_from(STRUCTURED_SESSION, 0)?
        .into_iter()
        .map(|row| json!({"seq": row.seq, "event": row.event}))
        .collect();
    let conn = rusqlite::Connection::open(app.join("acp_events.db"))?;
    let limits: Vec<(String, i64, bool)> = conn
        .prepare("SELECT window_kind, limited_until_ms, estimated FROM acp_account_limits ORDER BY window_kind")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({
        "profiles": profiles,
        "config": Config::load()?,
        "work_config": agent_of_empires::session::resolve_config("work")?,
        "state": AppStateConfig::load()?,
        "ordering": agent_of_empires::session::load_workspace_ordering()?,
        "events": events,
        "account_limits": limits,
    }))
}

fn files_under(dir: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            files.extend(files_under(&path)?);
        } else {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// `tests/fixtures/app-dirs/v1.26.0/README.md` lists what the fixture holds.
#[cfg(unix)]
#[test]
#[serial]
fn frozen_v1_26_0_app_dir_upgrades_to_current_schema() -> Result<()> {
    let _temp = hermetic_home();
    let app = agent_of_empires::session::get_app_dir()?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app-dirs/v1.26.0");
    copy_tree(&fixture, &app)?;

    agent_of_empires::migrations::run_migrations()?;
    assert_eq!(
        fs::read_to_string(app.join(".schema_version"))?
            .trim()
            .parse::<u32>()?,
        agent_of_empires::migrations::current_schema_version()
    );
    let upgraded = load_app_dir(&app)?;
    let files = files_under(&app)?;
    assert!(files
        .iter()
        .all(|path| !path.to_string_lossy().ends_with(".corrupt.jsonl")));

    let ids = |profile: &str| -> Vec<&str> {
        upgraded["profiles"][profile]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect()
    };
    assert_eq!(
        ids("default"),
        (1..=5)
            .map(|n| format!("012600000000000{n}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(ids("work"), ["0126000000000006", STRUCTURED_SESSION]);
    let row = |profile: &str, index: usize| &upgraded["profiles"][profile]["rows"][index];
    let groups: Vec<_> = (0..5)
        .map(|i| row("default", i)["group_path"].clone())
        .collect();
    assert_eq!(groups, ["frontend", "frontend", "multi", "frontend", ""]);
    assert_eq!(
        upgraded["profiles"]["default"]["groups"],
        json!([
            {"name": "frontend", "path": "frontend", "collapsed": false},
            {"name": "multi", "path": "multi", "collapsed": true}
        ])
    );
    assert_eq!(
        upgraded["profiles"]["work"]["groups"][0]["path"],
        "sandboxed"
    );
    let archived: Vec<bool> = (0..5)
        .map(|i| row("default", i).get("archived_at").is_some())
        .collect();
    assert_eq!(archived, [false, false, false, true, false]);
    let trashed: Vec<bool> = (0..5)
        .map(|i| row("default", i).get("trashed_at").is_some())
        .collect();
    assert_eq!(trashed, [false, false, false, false, true]);
    assert_eq!(row("default", 1)["worktree_info"]["branch"], "feature-x");
    assert_eq!(
        row("default", 2)["workspace_info"]["repos"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(row("work", 0)["sandbox_info"]["enabled"], true);
    assert_eq!(row("work", 1)["runtime"], "structured");

    // v070 lifts the favorite to a pin because `favorites_first` was on; v066 and
    // v069 drop the retired fields and move `sort_index` into the shared order.
    assert_eq!(row("default", 0)["pinned_at"], "2026-11-02T09:00:00Z");
    let raw = fs::read_to_string(app.join("profiles/default/sessions.json"))?;
    for retired in [
        "favorited_at",
        "started_at",
        "launch_resolved_executable",
        "sort_index",
    ] {
        assert!(!raw.contains(retired), "{retired}");
    }
    assert_eq!(
        upgraded["ordering"]["order"],
        json!([
            "/placeholder/projects/alpha::__session__::0126000000000001",
            "/placeholder/projects/alpha::feature-x"
        ])
    );
    assert_eq!(upgraded["state"]["group_by"], "group");
    assert_eq!(upgraded["state"]["sort_order"], "custom");
    assert_eq!(
        upgraded["state"]["setting_notices"],
        json!([{
            "key": "session.default_attach_mode",
            "from": "tmux",
            "to": "fixed",
            "version": "1.31.0"
        }])
    );

    let config = &upgraded["config"];
    assert_eq!(config["theme"]["name"], "dracula");
    assert_eq!(config["session"]["default_tool"], "codex");
    assert_eq!(config["session"]["confirm_before_quit"], false);
    assert_eq!(config["sound"]["enabled"], true);
    assert_eq!(upgraded["work_config"]["session"]["default_tool"], "claude");
    let raw = fs::read_to_string(app.join("config.toml"))?;
    for retired in [
        "favorites_first",
        "restart_wake_message",
        "on_start",
        "default_attach_mode",
        "new_session_mode",
        "click_action",
        "live_send_on_view_switch",
    ] {
        assert!(!raw.contains(retired), "{retired}");
    }

    let events: Vec<(u64, &str)> = upgraded["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            let variant = pair["event"].as_object().unwrap().keys().next().unwrap();
            (pair["seq"].as_u64().unwrap(), variant.as_str())
        })
        .collect();
    assert_eq!(
        events,
        [
            (1, "UserPromptSent"),
            (2, "ToolCallStarted"),
            (3, "ToolCallCompleted"),
            (4, "PlanUpdated"),
            (5, "UserPromptSent"),
            (6, "PromptCapabilities"),
            (7, "RateLimitAutoResumed"),
        ]
    );
    assert_eq!(
        upgraded["events"][4]["event"]["UserPromptSent"]["synthesized"],
        false
    );
    assert_eq!(
        upgraded["account_limits"],
        json!([
            ["five_hour", 1794048000000_i64, false],
            ["weekly#estimate", 1794045600000_i64, true]
        ])
    );

    agent_of_empires::migrations::run_migrations()?;
    assert_eq!(load_app_dir(&app)?, upgraded);
    assert_eq!(files_under(&app)?, files);
    Ok(())
}

/// Startup replays every migration when the marker is lost, so replaying them over
/// a current dir must leave its typed loads as they were.
#[cfg(unix)]
#[test]
#[serial]
fn missing_schema_marker_replays_safely_over_a_current_dir() -> Result<()> {
    let _temp = hermetic_home();
    let app = agent_of_empires::session::get_app_dir()?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app-dirs/v1.26.0");
    copy_tree(&fixture, &app)?;
    agent_of_empires::migrations::run_migrations()?;
    let current = load_app_dir(&app)?;

    fs::remove_file(app.join(".schema_version"))?;
    agent_of_empires::migrations::run_migrations()?;

    let after = load_app_dir(&app)?;
    assert_eq!(after, current);
    assert_eq!(
        fs::read_to_string(app.join(".schema_version"))?
            .trim()
            .parse::<u32>()?,
        agent_of_empires::migrations::current_schema_version()
    );
    Ok(())
}
