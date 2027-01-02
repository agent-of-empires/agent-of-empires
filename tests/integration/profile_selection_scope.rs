//! An exported-but-empty `AGENT_OF_EMPIRES_PROFILE` is one statement for a
//! read and a different one for a write. For the seven served reads an empty
//! value selects the configured default profile, because that is what the local
//! path does with an empty profile name. It is not "the user named no
//! profile": `aoe project add` reads the same field to decide whether the row
//! lands in the profile registry or the global one, and `aoe ps` reads it to
//! decide whether it looks at one profile or all of them. Both have always
//! treated an empty variable as a selection that resolves to the default, and
//! this pins that: the read rule must not reach the write path.

use agent_of_empires::session::{
    create_profile, set_default_profile, Instance, Storage, APP_DIR_NAME_XDG,
};
use serde_json::{json, Value};
use serial_test::serial;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::common::{hermetic_home, setup_temp_home, tmux_socket, EnvGuard};

/// Run the real binary against `home`. `profile` is what the user exported,
/// including the empty string: the whole subject of these tests is a variable
/// that is set and has no value, so it is never "absent" here by accident.
fn aoe(home: &Path, tmux_socket: &Path, profile: &str, args: &[&str]) -> String {
    let output = run_aoe(home, tmux_socket, profile, args);
    assert!(
        output.status.success(),
        "`aoe {}` with AGENT_OF_EMPIRES_PROFILE={profile:?} failed:\n{}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("stdout is utf-8")
}

fn run_aoe(home: &Path, tmux_socket: &Path, profile: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_aoe"))
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("AOE_TMUX_SOCKET", tmux_socket)
        .env("AGENT_OF_EMPIRES_PROFILE", profile)
        .env_remove("AOE_DAEMON_URL")
        .env_remove("AOE_DAEMON_TOKEN")
        .env_remove("AOE_NO_AUTOSTART")
        .args(args)
        .output()
        .expect("the aoe binary runs")
}

fn app_dir(home: &Path) -> PathBuf {
    home.join(".config").join(APP_DIR_NAME_XDG)
}

/// The rows in one scope's registry, or an empty inventory for a registry file
/// that was never written: which is the other half of the assertion.
fn registered(home: &Path, profile: Option<&str>) -> Vec<Value> {
    let path = match profile {
        Some(profile) => app_dir(home)
            .join("profiles")
            .join(profile)
            .join("projects.json"),
        None => app_dir(home).join("projects.json"),
    };
    match std::fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .unwrap_or_else(|e| panic!("{} is not a project registry: {e}", path.display())),
        Err(_) => Vec::new(),
    }
}

struct DaemonCleanup {
    home: PathBuf,
    socket: PathBuf,
}

impl Drop for DaemonCleanup {
    fn drop(&mut self) {
        _ = Command::new(env!("CARGO_BIN_EXE_aoe"))
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("AOE_TMUX_SOCKET", &self.socket)
            .env_remove("AOE_DAEMON_URL")
            .args(["serve", "--stop"])
            .output();
    }
}

#[test]
#[serial]
fn settings_explain_answers_for_the_named_profile() {
    let home = hermetic_home();
    let (home, socket) = (home.path(), tmux_socket());
    let named = |key| ["-p", "work", "settings", "explain", key];
    let refused = run_aoe(home, &socket, "", &named("worktree.enabled"));
    let refusal = String::from_utf8_lossy(&refused.stderr);
    assert!(refusal.contains("'work' does not exist"), "{refusal}");

    create_profile("work").expect("work");
    let app = app_dir(home);
    let global = "session.custom_agents.global = 'claude'\nsound.server_volume = 0.5\n";
    // Saving leaves out the normal volume and an agent default that is off.
    let work = "session.custom_agents.work = 'claude'\nsound.server_volume = 1.0\n\
        acp.acp_defaults.claude.pin_model = false\n";
    std::fs::write(app.join("config.toml"), global).expect("global config");
    std::fs::write(app.join("profiles/work/config.toml"), work).expect("work config");

    let agents = named("session.custom_agents");
    let volume = named("sound.server_volume");
    let defaults = named("acp.acp_defaults");
    let both = json!({"global": "claude", "work": "claude"});
    let own = "  source: profile value (work)\n  candidates";
    let merged = "  source: profile value (work)\n  merged key by key with the user value\n";
    let user = "  source: user value\n  candidates";
    for (variable, args, value, source) in [
        ("", &agents[..], both.clone(), merged),
        ("work", &agents[2..], both, merged),
        ("", &agents[2..], json!({"global": "claude"}), user),
        ("", &volume[..], json!(1.0), own),
        ("", &defaults[..], json!({"claude": {}}), own),
    ] {
        let answer = aoe(home, &socket, variable, args);
        let (shown, rest) = answer.split_once('\n').unwrap();
        let (_, shown) = shown.split_once(" = ").expect("a value");
        let shown: Value = serde_json::from_str(shown).expect("JSON");
        assert_eq!(shown, value, "{answer}");
        assert!(rest.starts_with(source), "{answer}");
    }
}

#[test]
#[serial]
fn agents_answers_for_the_named_profile() {
    let home = hermetic_home();
    let _shell = EnvGuard::new(&["SHELL"]).and_set("SHELL", "/bin/false");
    let (home, socket) = (home.path(), tmux_socket());
    let refused = run_aoe(home, &socket, "", &["-p", "work", "agents"]);
    let refusal = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(refusal.contains("'work' does not exist"), "{refusal}");

    create_profile("work").expect("work");
    let app = app_dir(home);
    // The non-finite volume is unrelated to agents and cannot pass through a whole-config merge.
    let global = "sound.server_volume = nan\n\
        session.custom_agents.global_custom = 'do-not-print-global-secret'\n\
        session.custom_agents.'' = 'do-not-print-empty-name-secret'\n\
        session.custom_agents.'  ' = 'do-not-print-blank-name-secret'\n\
        session.custom_agents.blank_custom = '   '\n";
    let work = "session.custom_agents.work_custom = 'do-not-print-work-secret'\n";
    std::fs::write(app.join("config.toml"), global).expect("global config");
    std::fs::write(app.join("profiles/work/config.toml"), work).expect("work config");
    for (variable, args, selected) in [
        ("", &["-p", "work", "agents"][..], true),
        ("work", &["agents"][..], true),
        ("", &["agents"][..], false),
    ] {
        let answer = aoe(home, &socket, variable, args);
        let rows: Vec<_> = answer
            .lines()
            .filter(|line| matches!(line.split_whitespace().next(), Some("✓" | "✗")))
            .collect();
        for (name, present) in [("global_custom", true), ("work_custom", selected)] {
            let matching: Vec<_> = rows
                .iter()
                .filter(|line| line.split_whitespace().nth(1) == Some(name))
                .collect();
            assert_eq!(matching.len(), usize::from(present), "{answer}");
            if present {
                assert_eq!(matching[0].split_whitespace().next(), Some("✓"), "{answer}");
            }
        }
        let counts = answer
            .lines()
            .find_map(|line| line.strip_suffix(" agents installed."))
            .expect("installed and total counts");
        let (installed, total) = counts.split_once('/').expect("two counts");
        assert_eq!(
            installed.parse::<usize>().unwrap(),
            1 + usize::from(selected),
            "{answer}"
        );
        assert_eq!(total.parse::<usize>().unwrap(), rows.len(), "{answer}");
        assert!(!answer.contains("blank_custom"), "{answer}");
        assert!(!answer.contains("do-not-print"), "{answer}");
    }
}

#[test]
#[serial]
fn agents_report_config_fallback_without_applying_broken_overrides() {
    let home = hermetic_home();
    let _shell = EnvGuard::new(&["SHELL"]).and_set("SHELL", "/bin/false");
    let (home, socket) = (home.path(), tmux_socket());
    create_profile("work").unwrap();
    let app = app_dir(home);
    let global = "session.custom_agents.global_custom = 'private-command'\n";
    let profile = "session.custom_agents.work_custom = 'private-command'\n";
    for (global, profile, global_applies) in [
        ("sound.server_volume = 'private-value'\n", profile, false),
        (global, "session.custom_agents.work_custom = 'private-command'\nworktree.enabled = 'private-value'\n", true),
        (global, "[session.custom_agents\n# private-value\n", true),
    ] {
        std::fs::write(app.join("config.toml"), global).unwrap();
        std::fs::write(app.join("profiles/work/config.toml"), profile).unwrap();
        let output = run_aoe(home, &socket, "", &["-p", "work", "agents"]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(stdout.contains("global_custom"), global_applies, "{stdout}");
        assert!(!stdout.contains("work_custom"), "{stdout}");
        if global_applies {
            assert!(stderr.contains("profile 'work'") && stderr.contains("ignored"), "{stderr}");
        } else {
            assert!(stderr.contains("defaults"), "{stderr}");
        }
        assert!(!stderr.contains("private-"), "{stderr}");
        assert!(!stdout.contains("private-"), "{stdout}");
    }
}

#[test]
#[serial]
fn agents_warn_about_missing_reset_alias_only_for_resolved_config() {
    let home = hermetic_home();
    let _shell = EnvGuard::new(&["SHELL"]).and_set("SHELL", "/bin/false");
    let _log = EnvGuard::new(&["AOE_LOG_LEVEL"]).and_set("AOE_LOG_LEVEL", "warn");
    let (home, socket) = (home.path(), tmux_socket());
    create_profile("work").unwrap();
    let app = app_dir(home);
    let global = r#"
logging.file_path = "agents-proof.log"
session.custom_agents.global-wrap = "global-wrapper"
session.agent_acp_cmd.global-wrap = "global-wrapper"
session.agent_execution_as.global-wrap = "claude"
session.agent_detect_as.bad-detect = "not-a-known-agent"
"#;
    let valid = r#"
session.custom_agents.profile-wrap = "profile-wrapper"
session.agent_acp_cmd.profile-wrap = "profile-wrapper"
session.agent_execution_as.profile-wrap = "claude"
session.agent_clear_alias.global-wrap = "/clear"
"#;
    std::fs::write(app.join("config.toml"), global).unwrap();
    let log_path = app.join("agents-proof.log");
    for (profile, content, warned, fallback) in [
        ("", valid, Some("global-wrap"), false),
        ("work", valid, Some("profile-wrap"), false),
        ("work", "[session\n", None, true),
    ] {
        std::fs::write(app.join("profiles/work/config.toml"), content).unwrap();
        if log_path.exists() {
            std::fs::remove_file(&log_path).unwrap();
        }
        let output = run_aoe(home, &socket, profile, &["agents"]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(stdout.contains("global-wrap"), "{stdout}");
        assert_eq!(
            stdout.contains("profile-wrap"),
            profile == "work" && !fallback,
            "{stdout}"
        );
        assert_eq!(
            stderr.contains("config of profile 'work' failed to load"),
            fallback,
            "{stderr}"
        );
        let log = std::fs::read_to_string(&log_path).expect("agents diagnostic log");
        assert!(
            log.contains("agent_detect_as: 'bad-detect' maps to unknown agent"),
            "{log}"
        );
        for name in ["global-wrap", "profile-wrap"] {
            assert_eq!(
                log.contains(&format!("agent_clear_alias: '{name}' runs Claude Code")),
                warned == Some(name),
                "{log}"
            );
        }
    }
}

#[test]
#[serial]
fn settings_explain_says_what_it_ignores_in_a_profile_config() {
    let home = hermetic_home();
    let (home, socket) = (home.path(), tmux_socket());
    create_profile("work").expect("work");
    let config = app_dir(home).join("profiles/work/config.toml");
    let explain = ["-p", "work", "settings", "explain", "worktree.enabled"];
    for (content, note) in [
        (
            "session.custom_agent.mine = 'claude'\n",
            "ignored: session.custom_agent",
        ),
        ("worktree.enabled = 'yes'\n", "invalid override value"),
    ] {
        std::fs::write(&config, content).expect("work config");
        let output = run_aoe(home, &socket, "", &explain);
        let told = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && told.contains(note), "{output:?}");
    }
}

/// An empty profile variable writes to main and reads the configured default.
/// The registry identifies the profile chosen by each operation.
#[test]
#[serial]
fn an_empty_profile_variable_writes_where_it_wrote_before_and_reads_as_the_default() {
    let home = setup_temp_home();
    let home = home.path().to_path_buf();
    let socket = tmux_socket();
    let _daemon = DaemonCleanup {
        home: home.clone(),
        socket: socket.clone(),
    };

    create_profile("main").expect("main");
    create_profile("other").expect("other");
    set_default_profile("main").expect("default");
    agent_of_empires::session::config::update_config(|config| config.systemd.enabled = false)
        .expect("disable scopes in the existing configuration");

    // A row registered in `other`, so the control below proves the row is
    // there at all when that profile is named.
    let id = "psscope0001";
    let title = "Scope";
    let mut instance = Instance::new(title, &home.to_string_lossy());
    instance.id = id.to_string();
    instance.title = title.to_string();
    let sessions = vec![instance];
    Storage::new_unwatched("other")
        .expect("other storage")
        .update(|i, g| {
            *i = sessions;
            *g = Vec::new();
            Ok(())
        })
        .expect("seed other");

    let repo = home.join("repo");
    std::fs::create_dir_all(&repo).expect("the directory to register");
    let canonical = repo.canonicalize().expect("canonical repo path");

    let added = aoe(
        &home,
        &socket,
        "",
        &["project", "add", repo.to_str().expect("utf-8 path")],
    );
    assert!(
        added.contains("repo"),
        "`aoe project add` says nothing about the row it added: {added}"
    );

    // The write landed in the profile registry of the profile the empty value
    // resolved to, and the global registry is still empty.
    let stored = registered(&home, Some("main"));
    assert_eq!(
        stored
            .iter()
            .map(|row| (row["name"].as_str(), row["path"].as_str()))
            .collect::<Vec<_>>(),
        vec![(Some("repo"), Some(canonical.to_string_lossy().as_ref()),)],
        "an empty AGENT_OF_EMPIRES_PROFILE must add to the default profile's registry"
    );
    assert!(
        registered(&home, None).is_empty(),
        "an empty AGENT_OF_EMPIRES_PROFILE must not add to the global registry"
    );

    // Empty profile selections read the configured default.
    let listed: Vec<Value> =
        serde_json::from_str(&aoe(&home, &socket, "", &["project", "list", "--json"]))
            .expect("project list --json");
    assert_eq!(
        serde_json::to_value(&listed).expect("rows"),
        serde_json::json!([{"name": "repo", "path": canonical.to_string_lossy(), "scope": "profile"}]),
        "an empty value must answer from the configured default profile"
    );
    let other: Vec<Value> = serde_json::from_str(&aoe(
        &home,
        &socket,
        "other",
        &["project", "list", "--json"],
    ))
    .expect("project list --json for the other profile");
    assert!(
        other.is_empty(),
        "the other profile's registry is empty and must answer empty: {other:?}"
    );

    // The read half is scoped by the same selection, and is read from the
    // registry rather than from the substrate. `aoe ps` only lists rows a live
    // tmux session provides, which makes the assertion depend on the runner's
    // tmux being able to create and expose a session; the registry is what
    // the selection actually chooses between, and it is deterministic.
    let scoped: Vec<Value> =
        serde_json::from_str(&aoe(&home, &socket, "", &["list", "--json"])).expect("list --json");
    assert!(
        !scoped.iter().any(|row| row["id"] == id),
        "an empty AGENT_OF_EMPIRES_PROFILE must read one profile's sessions: {scoped:?}"
    );
    // The control: the same row is there when the profile is named, so the
    // assertion above is about the scope and not about a row nobody can see.
    let named: Vec<Value> =
        serde_json::from_str(&aoe(&home, &socket, "", &["-p", "other", "list", "--json"]))
            .expect("list --json for the other profile");
    assert!(
        named.iter().any(|row| row["id"] == id),
        "the `other` profile's session must be visible when that profile is named: {named:?}"
    );
}
