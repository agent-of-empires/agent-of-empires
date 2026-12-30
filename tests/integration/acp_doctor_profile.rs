#![cfg(all(unix, debug_assertions))]

use std::path::Path;
use std::process::Command;

fn write_work_profile(home: &Path, environment: &str) {
    let profile = home
        .join("xdg")
        .join(agent_of_empires::session::APP_DIR_NAME_XDG)
        .join("profiles/work");
    std::fs::create_dir_all(&profile).expect("profile dir");
    let config = format!("environment = [\"{environment}\"]\n");
    std::fs::write(profile.join("config.toml"), config).expect("config");
}

fn doctor_row(home: &Path, path: &str, args: &[&str], name: &str) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_aoe"))
        .args(args)
        .args(["acp", "doctor", "--json"])
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("PATH", path)
        .output()
        .expect("run aoe");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    let agents = json["agents"].as_array().expect("agents").clone();
    let row = agents.into_iter().find(|agent| agent["name"] == name);
    row.unwrap_or_else(|| panic!("no {name} row"))
}

#[test]
fn acp_doctor_judges_a_path_tool_with_the_named_profiles_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path();
    let bin = home.join("bin");
    std::fs::create_dir(&bin).expect("bin dir");
    let tool = bin.join("opencode");
    agent_of_empires::session::test_support::write_script(&tool, "echo 1.0.0");
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let passes =
        |args: &[&str]| doctor_row(home, &path, args, "opencode")["version_issue"].is_null();
    assert!(!passes(&[]), "the default profile reports the old version");
    write_work_profile(home, "A=1");
    assert!(
        passes(&["-p", "work"]),
        "the profile's variable makes it a note"
    );
    assert!(!passes(&[]), "the default profile still reports it");
}

#[test]
fn acp_doctor_finds_an_adapters_cli_on_the_named_profiles_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path();
    let bin = home.join("work-bin");
    std::fs::create_dir(&bin).expect("bin dir");
    agent_of_empires::session::test_support::write_script(&bin.join("codex"), "");
    write_work_profile(home, &format!("PATH={}", bin.display()));

    let row = doctor_row(home, "/nonexistent", &["-p", "work"], "codex");

    assert_eq!(row["command_present"], true, "{row}");
}
