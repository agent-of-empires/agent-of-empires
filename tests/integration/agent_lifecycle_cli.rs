#![cfg(unix)]
//! The real `aoe add --launch` with a PATH-stubbed `claude`, an isolated HOME
//! and its own tmux socket.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Directory holding executable stubs so PATH-based detection reports them
/// installed. The TempDir must stay alive for the run; dropping it removes
/// the stubs (tests clean up after themselves).
fn stub_dir(names: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in(std::env::temp_dir()).expect("stub tempdir");
    use std::os::unix::fs::PermissionsExt;
    for name in names {
        let path = dir.path().join(name);
        let mut stub = std::fs::File::create(&path).expect("create stub");
        writeln!(stub, "#!/bin/sh").unwrap();
        writeln!(stub, "echo 0.14.0").unwrap();
        drop(stub);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    }
    let path = dir.path().to_path_buf();
    (dir, path)
}

fn isolated_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = home.join(".config");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&xdg).unwrap();
    (tmp, home, xdg)
}

fn write_config(xdg: &Path, session_toml: &str) {
    if session_toml.is_empty() {
        return;
    }
    let app = xdg.join(if cfg!(debug_assertions) {
        "agent-of-empires-dev"
    } else {
        "agent-of-empires"
    });
    std::fs::create_dir_all(&app).expect("create app dir");
    let config = format!(
        r#"[updates]
update_check_mode = "off"

[app_state]
has_seen_welcome = true
last_seen_version = "{}"

[session]
{}
"#,
        env!("CARGO_PKG_VERSION"),
        session_toml
    );
    std::fs::write(app.join("config.toml"), config).expect("write config");
}

fn run_aoe(home: &Path, xdg: &Path, stub: &Path, args: &[&str]) -> std::process::Output {
    let command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aoe"));
        command
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    stub.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", xdg)
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_RUNTIME_DIR", home.join("runtime"))
            .env("AOE_TMUX_SOCKET", home.join("tmux.sock"))
            .env_remove("AOE_DAEMON_URL")
            .env_remove("AOE_NO_AUTOSTART");
        command
    };
    let output = command().args(args).output().expect("run aoe");
    if args.first() == Some(&"add") {
        let stopped = command()
            .args(["serve", "--stop"])
            .output()
            .expect("stop isolated Daemon");
        assert!(stopped.status.success(), "{stopped:?}");
    }
    output
}

#[test]
#[serial_test::parallel]
fn cli_builtin_launch_keeps_prompt_and_project_path_literal() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    if !Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        agent_of_empires::test_require::skip_or_fail("tmux not available");
        return;
    }
    let (_tmp, home, xdg) = isolated_dirs();
    let (_stub_tmp, stub) = stub_dir(&["claude"]);
    struct LaunchCleanup<'a>(&'a Path, &'a Path, &'a Path);
    impl Drop for LaunchCleanup<'_> {
        fn drop(&mut self) {
            let _ = run_aoe(self.0, self.1, self.2, &["serve", "--stop"]);
            _ = Command::new("tmux")
                .arg("-S")
                .arg(self.0.join("tmux.sock"))
                .arg("kill-server")
                .output();
        }
    }
    let _cleanup = LaunchCleanup(&home, &xdg, &stub);
    write_config(
        &xdg,
        "default_tool = \"claude\"\n[systemd]\nenabled = false",
    );
    let profile = run_aoe(&home, &xdg, &stub, &["profile", "create", "default"]);
    assert!(profile.status.success(), "{profile:?}");
    let approved = run_aoe(&home, &xdg, &stub, &["hooks", "approve", "-p", "default"]);
    assert!(approved.status.success(), "{approved:?}");
    let observed = home.join("arguments");
    let cwd = home.join("cwd");
    let ready = home.join("ready");
    let injected = home.join("must-not-run");
    let script = stub.join("claude");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n--help) printf '%s\\n' '--session-id --resume --fork-session --name'; exit 0;;\n--version) echo '2.1.0'; exit 0;;\nesac\nprintf '%s\\0' \"$@\" > {}\npwd > {}\n: > {}\nexec sleep 60\n",
            shell_words::quote(observed.to_str().unwrap()),
            shell_words::quote(cwd.to_str().unwrap()),
            shell_words::quote(ready.to_str().unwrap()),
        ),
    )
    .unwrap();
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let prompt = format!(
        "Use --model $(:>{}) now",
        shell_words::quote(injected.to_str().unwrap())
    );
    let extra_args = format!("--append-system-prompt {}", shell_words::quote(&prompt));
    for (index, name) in ["plain-project", "repo[1]-Bob's-$(false)"]
        .into_iter()
        .enumerate()
    {
        let project = home.join(name);
        std::fs::create_dir_all(&project).unwrap();
        let output = run_aoe(
            &home,
            &xdg,
            &stub,
            &[
                "add",
                project.to_str().unwrap(),
                "-p",
                "default",
                "-t",
                &format!("literal-launch-{index}"),
                "--extra-args",
                &extra_args,
                "--launch",
            ],
        );
        assert!(output.status.success(), "{output:?}");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "agent never published argv: {output:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let bytes = std::fs::read(&observed).unwrap();
        let argv: Vec<_> = bytes
            .split(|byte| *byte == 0)
            .filter(|word| !word.is_empty())
            .map(|word| std::str::from_utf8(word).unwrap())
            .collect();
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--append-system-prompt", prompt.as_str()]),
            "{argv:?}"
        );
        assert!(
            !injected.exists(),
            "literal prompt executed a shell substitution"
        );
        assert_eq!(
            std::fs::read_to_string(&cwd).unwrap().trim_end(),
            project.canonicalize().unwrap().to_str().unwrap()
        );
        std::fs::remove_file(&ready).unwrap();
    }
}

#[test]
#[serial_test::parallel]
fn a_runner_uses_the_app_dir_its_daemon_hands_over() {
    let (_tmp, home, xdg) = isolated_dirs();
    // The one aoe would choose by itself.
    write_config(&xdg, "default_tool = \"claude\"");
    let given = home.join("given");
    let unknown = uuid::Uuid::new_v4().to_string();

    // No session is stored in `given`, so the runner opens its log there and refuses to start.
    let refused = run_aoe(
        &home,
        &xdg,
        &home,
        &[
            "__acp-runner",
            "--socket",
            home.join("runner.sock").to_str().unwrap(),
            "--session-id=s8584",
            "--agent-name=cat",
            "--cwd",
            home.to_str().unwrap(),
            "--source-profile=default",
            "--lifecycle-generation=5",
            "--establishment-attempt",
            &unknown,
            "--establishment-producer",
            &unknown,
            "--app-dir",
            given.to_str().unwrap(),
            "--",
            "cat",
        ],
    );

    assert!(!refused.status.success(), "{refused:?}");
    assert!(given.join("acp-workers/s8584.log").exists(), "{refused:?}");
    let own = std::fs::read_dir(&xdg).unwrap().next().unwrap().unwrap();
    assert!(!own.path().join("acp-workers").exists());
}
