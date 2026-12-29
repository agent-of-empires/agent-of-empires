use std::{fmt::Write as _, fs, path::Path, time::Duration};

use serial_test::parallel;

use crate::harness::{
    app_dir_in, require_tmux, session_by_title, wait_until, write_executable, TuiTestHarness,
};

const TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

fn quote(path: &Path) -> String {
    shell_words::quote(path.to_str().unwrap()).into_owned()
}

fn tmux(h: &TuiTestHarness, args: &[&str]) -> String {
    let output = h.tmux().args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn stopped_session(h: &TuiTestHarness, title: &str) -> String {
    h.add_session(&[
        h.project_path().to_str().unwrap(),
        "-t",
        title,
        "--tool",
        "fake-agent",
        "--terminal-view",
        "--cmd-override",
        "sleep 600",
    ])
}

fn attach_command(h: &TuiTestHarness, id: &str, status: &Path) -> String {
    let cli = h.cli_command(&["--no-autostart", "session", "attach", id]);
    let mut launch = String::new();
    for (name, value) in cli.get_envs() {
        let name = name.to_str().unwrap();
        if let Some(value) = value {
            write!(
                launch,
                "export {name}={}; ",
                shell_words::quote(value.to_str().unwrap())
            )
            .unwrap();
        } else {
            write!(launch, "unset {name}; ").unwrap();
        }
    }
    write!(
        launch,
        "{} --no-autostart session attach {id}; printf '%s' \"$?\" > {}; exec sleep 600",
        quote(Path::new(cli.get_program())),
        quote(status),
    )
    .unwrap();
    launch
}

fn attach_from_pty(h: &TuiTestHarness, id: &str, status: &Path) {
    let command = attach_command(h, id, status);
    h.tmux_new_detached(
        "attach-client",
        &format!("unset TMUX TMUX_PANE; export TERM=xterm-256color; {command}"),
    );
}

fn attach_caller_client(h: &TuiTestHarness, outer: &str, flags: &str) -> String {
    let socket = tmux(h, &["display-message", "-pt", "=caller:", "#{socket_path}"]);
    let command = format!(
        "unset TMUX TMUX_PANE; export TERM=xterm-256color; exec tmux -S {} attach-session {flags} -t =caller",
        quote(Path::new(&socket)),
    );
    h.tmux_new_detached(outer, &command);
    let outer_pane = format!("={outer}:");
    let pid = tmux(h, &["display-message", "-pt", &outer_pane, "#{pane_pid}"]);
    wait_until(TIMEOUT, POLL, || {
        let clients = tmux(h, &["list-clients", "-t", "=caller", "-F", "#{client_pid}"]);
        clients
            .lines()
            .any(|client| client == pid)
            .then_some(())
            .ok_or_else(|| format!("waiting for the caller's tmux client {pid}"))
    });
    pid
}

fn send_attach_from_caller(h: &TuiTestHarness, id: &str, status: &Path) {
    let attach = attach_command(h, id, status);
    tmux(h, &["send-keys", "-t", "=caller:", "-l", &attach]);
    tmux(h, &["send-keys", "-t", "=caller:", "Enter"]);
}

fn wait_for_exit(status: &Path) -> u8 {
    wait_until(TIMEOUT, POLL, || {
        fs::read_to_string(status)
            .map_err(|error| error.to_string())?
            .parse::<u8>()
            .map_err(|error| error.to_string())
    })
}

#[test]
#[parallel]
fn cli_session_attach_refuses_stopped_and_never_falls_back() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_refusal");
    h.stop_daemon_on_drop();
    let id = stopped_session(&h, "Attach refuses");
    let name = agent_of_empires::tmux::Session::generate_name(&id, "Attach refuses");
    let before = fs::read(h.sessions_path()).unwrap();
    let stopped = h.run_cli_err(&["session", "attach", &id]);
    assert!(stopped.contains("The session is not running"), "{stopped}");
    assert_eq!(fs::read(h.sessions_path()).unwrap(), before);
    assert!(!h.tmux_has_session(&name));

    h.run_cli_ok(&["session", "start", &id]);
    h.run_cli_ok(&["serve", "--stop"]);
    let running = fs::read(h.sessions_path()).unwrap();
    for (flags, reason) in [
        (&["--no-autostart"][..], "autostart is disabled"),
        (
            &["--daemon-url", "http://127.0.0.1:9"][..],
            "requires the local Daemon",
        ),
    ] {
        let error = h.run_cli_err(&[flags, &["session", "attach", &id]].concat());
        assert!(error.contains(reason), "{error}");
        assert_eq!(fs::read(h.sessions_path()).unwrap(), running);
        assert!(h.tmux_has_session(&name));
    }
}

#[test]
#[parallel]
fn cli_session_attach_refuses_each_contended_admission_lock() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_busy");
    h.stop_daemon_on_drop();
    let id = stopped_session(&h, "Attach busy");
    h.run_cli_ok(&["session", "start", &id]);
    let sessions = h.sessions_path();
    let profile = sessions.parent().unwrap();
    let paths = [
        app_dir_in(h.home_path()).join(format!(".session-title-{id}.lock")),
        profile.join(format!(".instance-lifecycle-{id}.lock")),
        profile.join(".storage.lock"),
    ];
    let open = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap()
    };
    for (index, path) in paths.iter().enumerate() {
        let held = open(path);
        wait_until(TIMEOUT, POLL, || {
            fs2::FileExt::try_lock_exclusive(&held).map_err(|error| error.to_string())
        });
        let error = h.run_cli_err(&["--no-autostart", "session", "attach", &id]);
        assert!(
            error.contains("The session is busy. Nothing was attached."),
            "{path:?}: {error}"
        );
        for released in &paths[..index] {
            fs2::FileExt::try_lock_exclusive(&open(released)).unwrap();
        }
        drop(held);
    }
}

#[test]
#[parallel]
fn cli_session_attach_rejects_respawn_after_admission() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_respawn");
    h.stop_daemon_on_drop();
    let title = "Attach respawn";
    let id = stopped_session(&h, title);
    h.run_cli_ok(&["session", "start", &id]);
    let target = format!(
        "={}",
        agent_of_empires::tmux::Session::generate_name(&id, title)
    );
    let pane = tmux(
        &h,
        &[
            "list-panes",
            "-t",
            &format!("{target}:"),
            "-F",
            "#{pane_id}",
        ],
    );
    let pid = tmux(&h, &["display-message", "-pt", &pane, "#{pane_pid}"]);
    let real_tmux = which::which("tmux").unwrap();
    let entered = h.home_path().join("handoff-entered");
    let release = h.home_path().join("handoff-release");
    let shim = h.install_path_command("tmux").join("tmux");
    write_executable(&shim, &format!(
        "#!/bin/sh\nif [ \"${{3-}}\" = if-shell ]; then\n  : > {}\n  while [ ! -e {} ]; do sleep .02; done\nfi\nexec {} \"$@\"\n",
        quote(&entered), quote(&release), quote(&real_tmux),
    ));
    let status = h.home_path().join("attach-exit");
    let release_handoff = ReleaseOnDrop(&release);
    attach_from_pty(&h, &id, &status);
    wait_until(TIMEOUT, POLL, || {
        entered
            .is_file()
            .then_some(())
            .ok_or_else(|| "not admitted".into())
    });
    tmux(&h, &["respawn-pane", "-k", "-t", &pane, "sleep 600"]);
    assert_ne!(
        tmux(&h, &["display-message", "-pt", &pane, "#{pane_pid}"]),
        pid
    );
    drop(release_handoff);
    assert_eq!(wait_for_exit(&status), 1);
    let error = tmux(&h, &["capture-pane", "-pt", "=attach-client:"]);
    assert!(
        error.contains("The selected pane changed. Nothing was attached."),
        "{error}"
    );
    assert!(tmux(&h, &["list-clients", "-t", &target]).is_empty());
}

#[test]
#[parallel]
fn cli_session_attach_refuses_a_tmux_client_with_a_private_active_pane() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_private_pane");
    h.stop_daemon_on_drop();
    let title = "Attach private pane";
    let id = stopped_session(&h, title);
    h.run_cli_ok(&["session", "start", &id]);
    let name = agent_of_empires::tmux::Session::generate_name(&id, title);
    h.tmux_new_detached("caller", "exec /bin/sh");
    attach_caller_client(&h, "attach-client", "-f active-pane");
    let status = h.home_path().join("attach-exit");
    send_attach_from_caller(&h, &id, &status);
    assert_eq!(wait_for_exit(&status), 1);
    let output = tmux(&h, &["capture-pane", "-pt", "=caller:"]);
    assert!(
        output.contains("This tmux client chooses its own active pane"),
        "{output}"
    );
    assert!(tmux(&h, &["list-clients", "-t", &format!("={name}")]).is_empty());
}

#[test]
#[parallel]
fn cli_session_attach_refuses_an_ambiguous_linked_caller_pane() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_linked_pane");
    h.stop_daemon_on_drop();
    let id = stopped_session(&h, "Attach linked caller");
    h.run_cli_ok(&["session", "start", &id]);
    h.tmux_new_detached("caller", "exec /bin/sh");
    tmux(&h, &["new-session", "-d", "-t", "caller", "-s", "linked"]);
    let status = h.home_path().join("attach-exit");
    send_attach_from_caller(&h, &id, &status);
    assert_eq!(wait_for_exit(&status), 1);
    let output = tmux(&h, &["capture-pane", "-pt", "=caller:"]);
    assert!(
        output.contains("The caller's pane is not unique to one tmux session"),
        "{output}"
    );
}

#[test]
#[parallel]
fn cli_session_attach_switches_its_client_to_an_archived_shell_pane() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_nested_archived");
    h.stop_daemon_on_drop();
    let tool = h.install_path_command("fake-agent").join("fake-agent");
    write_executable(&tool, "#!/bin/sh\nexec sleep 600\n");
    let title = "Attach archived";
    let id = h.add_session(&[
        h.project_path().to_str().unwrap(),
        "-t",
        title,
        "--tool",
        "fake-agent",
        "--terminal-view",
    ]);
    h.run_cli_ok(&["session", "start", &id]);
    h.run_cli_ok(&["session", "archive", &id, "--no-kill"]);
    let archived_at = session_by_title(&h.read_sessions(), title)["archived_at"].clone();
    assert!(archived_at.is_string());
    let name = agent_of_empires::tmux::Session::generate_name(&id, title);
    let target = format!("={name}");
    let window = format!("{target}:");
    let pane = tmux(&h, &["display-message", "-pt", &window, "#{pane_id}"]);
    tmux(&h, &["respawn-pane", "-k", "-t", &pane, "exec /bin/sh -i"]);
    wait_until(TIMEOUT, POLL, || {
        let foreground = tmux(
            &h,
            &["display-message", "-pt", &pane, "#{pane_current_command}"],
        );
        matches!(foreground.as_str(), "sh" | "dash" | "bash")
            .then_some(())
            .ok_or_else(|| format!("waiting for the shell, saw {foreground}"))
    });
    let admitted = tmux(
        &h,
        &["display-message", "-pt", &window, "#{pane_id}|#{pane_pid}"],
    );
    tmux(&h, &["split-window", "-t", &window, "sleep 600"]);
    assert_ne!(
        tmux(
            &h,
            &["display-message", "-pt", &window, "#{pane_id}|#{pane_pid}"]
        ),
        admitted
    );

    tmux(
        &h,
        &[
            "set-option",
            "-t",
            &target,
            "update-environment",
            "AOE_INSTANCE_ID",
        ],
    );
    h.tmux_new_detached("caller", "exec /bin/sh");
    let client = attach_caller_client(&h, "attach-client", "");
    let other = attach_caller_client(&h, "other-client", "");
    tmux(&h, &["send-keys", "-t", "=attach-client:", "-l", " "]);
    wait_until(TIMEOUT, POLL, || {
        (tmux(&h, &["display-message", "-pt", "=caller:", "#{client_pid}"]) == client)
            .then_some(())
            .ok_or_else(|| "waiting for tmux to prefer the client that just sent input".into())
    });
    let status = h.home_path().join("attach-exit");
    send_attach_from_caller(&h, &id, &status);
    assert_eq!(wait_for_exit(&status), 0);
    assert_eq!(
        tmux(&h, &["list-clients", "-t", &target, "-F", "#{client_pid}"]),
        client
    );
    assert_eq!(
        tmux(
            &h,
            &["list-clients", "-t", "=caller", "-F", "#{client_pid}"]
        ),
        other
    );
    assert_eq!(
        tmux(
            &h,
            &["show-environment", "-h", "-t", &target, "AOE_INSTANCE_ID"]
        ),
        format!("AOE_INSTANCE_ID={id}")
    );
    assert_eq!(
        tmux(
            &h,
            &["display-message", "-pt", &window, "#{pane_id}|#{pane_pid}"]
        ),
        admitted
    );
    assert_eq!(
        session_by_title(&h.read_sessions(), title)["archived_at"],
        archived_at
    );
}

struct ReleaseOnDrop<'a>(&'a Path);

impl Drop for ReleaseOnDrop<'_> {
    fn drop(&mut self) {
        let _ = fs::write(self.0, "release");
    }
}

#[test]
#[parallel]
fn cli_session_attach_preserves_pi_identity_after_detach_and_daemon_restart() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_capture");
    h.stop_daemon_on_drop();
    let store = h.home_path().join("pi-sessions");
    fs::create_dir(&store).unwrap();
    let store = fs::canonicalize(store).unwrap();
    h.set_env("PI_CODING_AGENT_SESSION_DIR", &store);
    let published = h.home_path().join("pi-published");
    let pi = h.install_path_command("pi").join("pi");
    write_executable(
        &pi,
        &format!(
            r#"#!/bin/sh
set -eu
if [ "${{1-}}" = --help ]; then
    printf '%s\n' '--extension <path>' '--session-id <id>' '--session <path>'
    exit 0
fi
suffix=${{AOE_SESSION_SOURCE:+.$AOE_SESSION_SOURCE}}
while IFS= read -r sid; do
    file="$PI_CODING_AGENT_SESSION_DIR/attach_$sid.jsonl"
    printf '{{"type":"session","version":3,"id":"%s","cwd":"%s"}}\n' "$sid" "$PWD" > "$file"
    printf '%s' "$sid" > "$AOE_SESSION_ID_FILE$suffix"
    printf '%s' "$file" > "$(dirname "$AOE_SESSION_ID_FILE")/session_path$suffix"
    printf '%s' "$sid" > {}
done
"#,
            quote(&published)
        ),
    );
    let title = "AttachPi";
    let id = h.add_session(&[
        h.project_path().to_str().unwrap(),
        "-t",
        title,
        "--tool",
        "pi",
        "--terminal-view",
    ]);
    h.run_cli_ok(&["session", "start", &id]);
    let name = agent_of_empires::tmux::Session::generate_name(&id, title);
    let target = format!("={name}");
    let window = format!("{target}:");
    let original = tmux(
        &h,
        &["display-message", "-pt", &window, "#{pane_id}|#{pane_pid}"],
    );
    tmux(&h, &["split-window", "-t", &window, "sleep 600"]);
    assert_ne!(
        tmux(
            &h,
            &["display-message", "-pt", &window, "#{pane_id}|#{pane_pid}"]
        ),
        original,
        "the client must select the admitted pane, not just its session"
    );
    let exit = h.home_path().join("attach-exit");
    attach_from_pty(&h, &id, &exit);
    let clients = || tmux(&h, &["list-clients", "-t", &target, "-F", "#{client_pid}"]);
    wait_until(TIMEOUT, POLL, || {
        (!clients().is_empty()).then_some(()).ok_or_else(|| {
            format!(
                "waiting for native attach: {}",
                tmux(&h, &["capture-pane", "-pt", "=attach-client:"])
            )
        })
    });

    h.run_cli_ok(&["serve", "--stop"]);
    let before_detach = fs::read(h.sessions_path()).unwrap();
    let sid = "019342ab-1234-7def-8901-dddddddddddd";
    tmux(&h, &["send-keys", "-l", "-t", "=attach-client:", sid]);
    tmux(&h, &["send-keys", "-t", "=attach-client:", "Enter"]);
    wait_until(TIMEOUT, POLL, || {
        fs::read_to_string(&published)
            .is_ok_and(|value| value == sid)
            .then_some(())
            .ok_or_else(|| "agent has not published the new identity".into())
    });
    tmux(&h, &["detach-client", "-s", &target]);
    assert_eq!(wait_for_exit(&exit), 0);
    assert_eq!(fs::read(h.sessions_path()).unwrap(), before_detach);

    h.run_cli_ok(&["serve", "--core-only", "--daemon"]);
    wait_until(TIMEOUT, POLL, || {
        let sessions = h.read_sessions();
        let row = session_by_title(&sessions, title);
        let expected_path = store.join(format!("attach_{sid}.jsonl"));
        (row["agent_session_id"] == sid
            && row["pi_session_path"] == expected_path.to_str().unwrap())
        .then_some(())
        .ok_or_else(|| "Daemon has not persisted the original pane's conversation".into())
    });
    assert_eq!(
        tmux(
            &h,
            &["display-message", "-pt", &window, "#{pane_id}|#{pane_pid}"]
        ),
        original
    );
}
