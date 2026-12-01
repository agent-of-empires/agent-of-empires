//! Integration tests for the migration pipeline: execution, versioning, and idempotency.

use agent_of_empires::acp::event_store::EventStore;
use anyhow::Result;
use serde_json::json;
use serial_test::serial;
use std::fs;
use std::path::Path;

use crate::common::{setup_temp_home, EnvGuard, TestHome};

/// A temp home whose PATH holds no `docker`: v002 probes it, and the real
/// daemon must never be touched. Restored on drop.
fn hermetic_home() -> TestHome {
    let mut home = setup_temp_home();
    let empty_bin = home.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    home.env.set("PATH", empty_bin);
    home
}

/// A fresh app dir, and one whose version file reads 0, both advance to the
/// current schema version; a second run leaves the file untouched.
#[test]
#[serial]
fn migrations_advance_to_current_version_once() -> Result<()> {
    let current = agent_of_empires::migrations::current_schema_version();
    for seed in [None, Some("0")] {
        let _temp = hermetic_home();
        let version_path = agent_of_empires::session::get_app_dir()?.join(".schema_version");
        assert!(!version_path.exists());
        if let Some(seed) = seed {
            fs::write(&version_path, seed)?;
        }

        agent_of_empires::migrations::run_migrations()?;
        let after_first = fs::read_to_string(&version_path)?;
        assert_eq!(after_first.trim().parse::<u32>()?, current, "{seed:?}");

        agent_of_empires::migrations::run_migrations()?;
        assert_eq!(fs::read_to_string(&version_path)?, after_first, "{seed:?}");
    }
    Ok(())
}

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

#[test]
#[serial]
fn schema_v30_runs_pr_conversation_migrations() -> Result<()> {
    let _temp = hermetic_home();
    let app = agent_of_empires::session::get_app_dir()?;
    let sessions = app.join("sessions.json");
    fs::write(app.join(".schema_version"), "30")?;
    fs::write(
        &sessions,
        r#"[{"id":"3030303030303030","agent_session_id":"legacy","retroactive_capture_excludes":["excluded"]}]"#,
    )?;

    agent_of_empires::migrations::run_migrations()?;

    let rows: serde_json::Value = serde_json::from_str(&fs::read_to_string(&sessions)?)?;
    assert_eq!(rows[0]["agent_session_binding"]["session_id"], "legacy");
    assert_eq!(
        rows[0]["retroactive_capture_excludes"][0]["session_id"],
        "excluded"
    );
    assert_eq!(
        fs::read_to_string(app.join(".schema_version"))?.parse::<u32>()?,
        agent_of_empires::migrations::current_schema_version()
    );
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
    let store = EventStore::open(&app.join("acp_events.db"), 500)?;
    let events = store.replay_from(STRUCTURED_SESSION, 0);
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
    assert_eq!(row("work", 1)["view"], "structured");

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

    let config = &upgraded["config"];
    assert_eq!(config["theme"]["name"], "dracula");
    assert_eq!(config["session"]["default_tool"], "codex");
    assert_eq!(config["session"]["confirm_before_quit"], false);
    assert_eq!(config["sound"]["enabled"], true);
    assert_eq!(upgraded["work_config"]["session"]["default_tool"], "claude");
    let raw = fs::read_to_string(app.join("config.toml"))?;
    for retired in ["favorites_first", "restart_wake_message", "on_start"] {
        assert!(!raw.contains(retired), "{retired}");
    }

    let events: Vec<(u64, &str)> = upgraded["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            let variant = pair[1].as_object().unwrap().keys().next().unwrap();
            (pair[0].as_u64().unwrap(), variant.as_str())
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
        upgraded["events"][4][1]["UserPromptSent"]["synthesized"],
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

    let mut after = load_app_dir(&app)?;
    // v008 cannot tell a lost marker from a pre-v008 install, so it pins the empty
    // `default_profile` to `default`. Here both resolve to the same profile.
    for config in ["config", "work_config"] {
        assert_eq!(current[config]["default_profile"], "");
        assert_eq!(after[config]["default_profile"], "default");
        after[config]["default_profile"] = current[config]["default_profile"].clone();
    }
    assert_eq!(after, current);
    assert_eq!(
        fs::read_to_string(app.join(".schema_version"))?
            .trim()
            .parse::<u32>()?,
        agent_of_empires::migrations::current_schema_version()
    );
    Ok(())
}
