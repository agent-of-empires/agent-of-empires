#![cfg(all(unix, debug_assertions))]

use std::process::Command;

#[test]
fn acp_doctor_judges_a_path_tool_with_the_named_profiles_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path();
    let bin = home.join("bin");
    std::fs::create_dir(&bin).expect("bin dir");
    let tool = bin.join("opencode");
    agent_of_empires::session::test_support::write_script(&tool, "echo 1.0.0");
    let doctor = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_aoe"))
            .args(args)
            .args(["acp", "doctor", "--json"])
            .env_clear()
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .expect("run aoe");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
        let agents = json["agents"].as_array().expect("agents").clone();
        let row = agents.into_iter().find(|agent| agent["name"] == "opencode");
        row.expect("opencode row")["version_issue"].is_null()
    };
    assert!(!doctor(&[]), "the default profile reports the old version");
    let app = home
        .join("xdg")
        .join(agent_of_empires::session::APP_DIR_NAME_XDG);
    let profile = app.join("profiles/work");
    std::fs::create_dir_all(&profile).expect("profile dir");
    std::fs::write(profile.join("config.toml"), "environment = [\"A=1\"]\n").expect("config");
    assert!(
        doctor(&["-p", "work"]),
        "the profile's variable makes it a note"
    );
    assert!(!doctor(&[]), "the default profile still reports it");
}

#[test]
fn acp_doctor_finds_an_adapters_cli_on_the_named_profiles_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path();
    let bin = home.join("work-bin");
    std::fs::create_dir(&bin).expect("bin dir");
    agent_of_empires::session::test_support::write_script(&bin.join("codex"), "");
    let profile = home
        .join("xdg")
        .join(agent_of_empires::session::APP_DIR_NAME_XDG)
        .join("profiles/work");
    std::fs::create_dir_all(&profile).expect("profile dir");
    let environment = format!("environment = [\"PATH={}\"]\n", bin.display());
    std::fs::write(profile.join("config.toml"), environment).expect("config");

    let out = Command::new(env!("CARGO_BIN_EXE_aoe"))
        .args(["-p", "work", "acp", "doctor", "--json"])
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("PATH", home.join("empty"))
        .output()
        .expect("run aoe");

    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    let agents = json["agents"].as_array().expect("agents");
    let row = agents.iter().find(|agent| agent["name"] == "codex");
    let row = row.expect("codex row");
    assert_eq!(row["command_present"], true, "{row}");
}
