use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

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

const SSH_SOCKET: &str = "/attach-test/ssh-agent.sock";

fn attach_caller_client(h: &TuiTestHarness, outer: &str, source: &str, flags: &str) -> String {
    let target = format!("={source}");
    let socket = tmux(
        h,
        &[
            "display-message",
            "-pt",
            &format!("{target}:"),
            "#{socket_path}",
        ],
    );
    let command = format!(
        "unset TMUX TMUX_PANE; export TERM=xterm-256color SSH_AUTH_SOCK={SSH_SOCKET}; \
         exec tmux -S {} attach-session {flags} -t '{target}'",
        quote(Path::new(&socket)),
    );
    h.tmux_new_detached(outer, &command);
    let outer_pane = format!("={outer}:");
    let pid = tmux(h, &["display-message", "-pt", &outer_pane, "#{pane_pid}"]);
    wait_until(TIMEOUT, POLL, || {
        let clients = clients(h, &target);
        clients
            .lines()
            .any(|client| client == pid)
            .then_some(())
            .ok_or_else(|| format!("waiting for the caller's tmux client {pid}"))
    });
    pid
}

fn clients(h: &TuiTestHarness, target: &str) -> String {
    tmux(h, &["list-clients", "-t", target, "-F", "#{client_pid}"])
}

fn session_target(id: &str, title: &str) -> String {
    format!(
        "={}",
        agent_of_empires::tmux::Session::generate_name(id, title)
    )
}

fn pane_identity(h: &TuiTestHarness, pane: &str) -> String {
    tmux(
        h,
        &["display-message", "-pt", pane, "#{pane_id}|#{pane_pid}"],
    )
}

fn split_decoy(h: &TuiTestHarness, window: &str) -> String {
    let admitted = pane_identity(h, window);
    tmux(h, &["split-window", "-t", window, "sleep 600"]);
    assert_ne!(pane_identity(h, window), admitted);
    admitted
}

fn wait_attached(h: &TuiTestHarness, target: &str) {
    wait_until(TIMEOUT, POLL, || {
        (!clients(h, target).is_empty())
            .then_some(())
            .ok_or_else(|| {
                format!(
                    "waiting for native attach: {}",
                    tmux(h, &["capture-pane", "-pt", "=attach-client:"])
                )
            })
    });
}

fn prefer_client(h: &TuiTestHarness, client: &str) {
    let pane = tmux(h, &["display-message", "-pt", "=caller:", "#{pane_id}"]);
    tmux(h, &["send-keys", "-t", "=attach-client:", "-l", " "]);
    wait_until(TIMEOUT, POLL, || {
        (tmux(h, &["display-message", "-pt", &pane, "#{client_pid}"]) == client)
            .then_some(())
            .ok_or_else(|| "waiting for tmux to prefer the client that just sent input".into())
    });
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
    let stopped = h.run_cli_err(&["session", "attach", "Attach refuses"]);
    assert!(stopped.contains("The session is not running"), "{stopped}");
    assert!(
        stopped.contains(&format!("session start -- {id}")),
        "{stopped}"
    );
    assert!(
        stopped.contains(&format!("session capture -- {id}")),
        "{stopped}"
    );
    let missing = h.run_cli_err(&["session", "attach", "not-a-session"]);
    assert!(
        missing.contains("Session not found: not-a-session"),
        "{missing}"
    );
    assert!(missing.contains("`aoe list`"), "{missing}");
    assert!(!missing.contains("HTTP"), "{missing}");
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
    let (release_handoff, status) = block_handoff(&mut h, &id);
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
    attach_caller_client(&h, "attach-client", "caller", "-f active-pane");
    let flags = tmux(
        &h,
        &["list-clients", "-t", "=caller", "-F", "#{client_flags}"],
    );
    if !flags.split(',').any(|flag| flag == "active-pane") {
        return;
    }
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
fn cli_session_attach_switches_a_grouped_client_and_preserves_hidden_metadata() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_grouped_pane");
    h.stop_daemon_on_drop();
    let title = "Attach grouped caller";
    let id = stopped_session(&h, title);
    h.run_cli_ok(&["session", "start", &id]);
    let target = session_target(&id, title);
    let window = format!("{target}:");
    let admitted = split_decoy(&h, &window);
    tmux(
        &h,
        &[
            "set-option",
            "-t",
            &window,
            "update-environment",
            "SSH_AUTH_SOCK AOE_INSTANCE_ID",
        ],
    );
    h.tmux_new_detached("caller", "exec /bin/sh");
    tmux(&h, &["new-session", "-d", "-t", "caller", "-s", "linked"]);
    let client = attach_caller_client(&h, "attach-client", "linked", "");
    prefer_client(&h, &client);

    let status = h.home_path().join("attach-exit");
    send_attach_from_caller(&h, &id, &status);
    assert_eq!(wait_for_exit(&status), 0);
    assert_eq!(clients(&h, &target), client);
    assert_eq!(pane_identity(&h, &window), admitted);
    assert_eq!(
        tmux(
            &h,
            &["show-environment", "-h", "-t", &target, "AOE_INSTANCE_ID"]
        ),
        format!("AOE_INSTANCE_ID={id}")
    );
}

#[test]
#[parallel]
fn cli_session_attach_refuses_a_grouped_pane_with_an_outside_link() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_linked_pane");
    h.stop_daemon_on_drop();
    let title = "Attach linked caller";
    let id = stopped_session(&h, title);
    h.run_cli_ok(&["session", "start", &id]);
    h.tmux_new_detached("caller", "exec /bin/sh");
    h.tmux_new_detached("outside", "exec /bin/sh");
    tmux(&h, &["new-session", "-d", "-t", "caller", "-s", "linked"]);
    tmux(&h, &["link-window", "-s", "=caller:", "-t", "=outside:9"]);
    let client = attach_caller_client(&h, "attach-client", "linked", "");
    prefer_client(&h, &client);

    let status = h.home_path().join("attach-exit");
    send_attach_from_caller(&h, &id, &status);
    assert_eq!(wait_for_exit(&status), 1);
    let output = tmux(&h, &["capture-pane", "-pt", "=caller:"]);
    assert!(
        output.contains("linked outside a tmux session group"),
        "{output}"
    );
    assert_eq!(clients(&h, "=linked"), client);
    assert!(clients(&h, &session_target(&id, title)).is_empty());
}

fn archived_shell(h: &mut TuiTestHarness, title: &str) -> String {
    let tool = h.install_path_command("fake-agent").join("fake-agent");
    write_executable(&tool, "#!/bin/sh\nexec sleep 600\n");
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
    let window = format!("{}:", session_target(&id, title));
    let pane = tmux(h, &["display-message", "-pt", &window, "#{pane_id}"]);
    tmux(h, &["respawn-pane", "-k", "-t", &pane, "exec /bin/sh -i"]);
    wait_until(TIMEOUT, POLL, || {
        let foreground = tmux(
            h,
            &["display-message", "-pt", &pane, "#{pane_current_command}"],
        );
        matches!(foreground.as_str(), "sh" | "dash" | "bash")
            .then_some(())
            .ok_or_else(|| format!("waiting for the shell, saw {foreground}"))
    });
    id
}

#[test]
#[parallel]
fn cli_session_attach_switches_its_client_to_an_archived_shell_pane() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_nested_archived");
    h.stop_daemon_on_drop();
    let title = "Attach archived";
    let id = archived_shell(&mut h, title);
    let archived_at = session_by_title(&h.read_sessions(), title)["archived_at"].clone();
    assert!(archived_at.is_string());
    let target = session_target(&id, title);
    let window = format!("{target}:");
    let admitted = split_decoy(&h, &window);
    tmux(
        &h,
        &[
            "set-option",
            "-t",
            &window,
            "update-environment",
            "SSH_AUTH_SOCK",
        ],
    );
    h.tmux_new_detached("caller", "exec /bin/sh");
    let client = attach_caller_client(&h, "attach-client", "caller", "");
    let other = attach_caller_client(&h, "other-client", "caller", "");
    prefer_client(&h, &client);

    let status = h.home_path().join("attach-exit");
    send_attach_from_caller(&h, &id, &status);
    assert_eq!(wait_for_exit(&status), 0);
    assert_eq!(clients(&h, &target), client);
    assert_eq!(clients(&h, "=caller"), other);
    assert_eq!(pane_identity(&h, &window), admitted);
    if !tmux(
        &h,
        &["display-message", "-pt", &window, "#{update-environment}"],
    )
    .is_empty()
    {
        assert_eq!(
            tmux(&h, &["show-environment", "-t", &target, "SSH_AUTH_SOCK"]),
            format!("SSH_AUTH_SOCK={SSH_SOCKET}")
        );
    }
    assert_eq!(
        session_by_title(&h.read_sessions(), title)["archived_at"],
        archived_at
    );
}

/// A hook of the user can hold tmux's queue, so none may run between the checks and the attach.
#[test]
#[parallel]
fn cli_session_attach_takes_the_theme_color_off_after_the_handoff() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_color");
    h.stop_daemon_on_drop();
    let title = "Attach color";
    let id = stopped_session(&h, title);
    h.run_cli_ok(&["session", "start", &id]);
    let target = session_target(&id, title);
    let window = format!("{target}:");
    let style =
        |h: &TuiTestHarness| tmux(h, &["display-message", "-pt", &window, "#{window-style}"]);
    wait_until(TIMEOUT, POLL, || {
        let style = style(&h);
        style.starts_with("bg=#").then_some(()).ok_or(style)
    });
    let log = h.home_path().join("attached");
    let hook = format!(
        "if-shell -F '#{{&&:#{{hook_flag_u}},#{{==:#{{hook_argument_0}},window-style}}}}' \
         \"run-shell 'echo #{{session_attached}} >> {}'\"",
        log.display()
    );
    let (handoff, _status) = block_handoff(&mut h, &id);
    // Its poll takes the color off an attached window as well.
    h.run_cli_ok(&["serve", "--stop"]);
    assert!(style(&h).starts_with("bg=#"), "{}", style(&h));
    tmux(&h, &["set-hook", "-g", "after-set-option", &hook]);
    drop(handoff);
    let seen = wait_until(TIMEOUT, POLL, || {
        let seen = fs::read_to_string(&log).map_err(|error| error.to_string())?;
        seen.ends_with('\n')
            .then_some(seen)
            .ok_or("no entry".into())
    });
    assert_eq!(seen.lines().next(), Some("1"));
    assert_eq!(style(&h), "default");
}

#[test]
#[parallel]
fn cli_session_attach_keeps_the_pane_when_its_foreground_changes() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_foreground");
    h.stop_daemon_on_drop();
    let title = "Attach foreground";
    let id = archived_shell(&mut h, title);
    let target = session_target(&id, title);
    let window = format!("{target}:");
    let identity = pane_identity(&h, &window);
    let (handoff, status) = block_handoff(&mut h, &id);
    tmux(&h, &["send-keys", "-t", &window, "sleep 600", "Enter"]);
    wait_until(TIMEOUT, POLL, || {
        let foreground = tmux(
            &h,
            &["display-message", "-pt", &window, "#{pane_current_command}"],
        );
        (foreground == "sleep").then_some(()).ok_or(foreground)
    });
    assert_eq!(pane_identity(&h, &window), identity);
    drop(handoff);
    wait_attached(&h, &target);
    tmux(&h, &["detach-client", "-s", &target]);
    assert_eq!(wait_for_exit(&status), 0);
}

#[test]
#[parallel]
fn cli_session_attach_refuses_when_a_modal_pane_obstructs_the_admitted_pane() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_modal");
    h.stop_daemon_on_drop();
    let title = "Attach modal";
    let id = stopped_session(&h, title);
    h.run_cli_ok(&["session", "start", &id]);
    let commands = tmux(&h, &["list-commands"]);
    if !commands.lines().any(|line| {
        line.starts_with("new-pane ")
            && line
                .split_once('[')
                .and_then(|(_, usage)| usage.split_once(']'))
                .is_some_and(|(flags, _)| flags.contains('O'))
    }) {
        return;
    }
    let target = session_target(&id, title);
    let window = format!("{target}:");
    let (handoff, status) = block_handoff(&mut h, &id);
    tmux(&h, &["new-pane", "-O", "-t", &window, "sleep 600"]);
    assert!(!tmux(
        &h,
        &["display-message", "-pt", &window, "#{window_modal_pane}"]
    )
    .is_empty());
    drop(handoff);
    assert_eq!(wait_for_exit(&status), 1);
    assert!(clients(&h, &target).is_empty());
}

fn block_handoff(h: &mut TuiTestHarness, id: &str) -> (ReleaseOnDrop, PathBuf) {
    let real_tmux = which::which("tmux").unwrap();
    let entered = h.home_path().join("handoff-entered");
    let release = h.home_path().join("handoff-release");
    let shim = h.install_path_command("tmux").join("tmux");
    write_executable(&shim, &format!(
        "#!/bin/sh\nif [ \"${{3-}}\" = if-shell ]; then\n  : > {}\n  while [ ! -e {} ]; do sleep .02; done\nfi\nexec {} \"$@\"\n",
        quote(&entered), quote(&release), quote(&real_tmux),
    ));
    let status = h.home_path().join("attach-exit");
    let handoff = ReleaseOnDrop(release);
    attach_from_pty(h, id, &status);
    wait_until(TIMEOUT, POLL, || {
        assert!(
            !status.exists(),
            "attach ended before the handoff: {}",
            tmux(h, &["capture-pane", "-pt", "=attach-client:"])
        );
        entered
            .is_file()
            .then_some(())
            .ok_or_else(|| "not admitted".into())
    });
    (handoff, status)
}

struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "release");
    }
}

fn install_pi_identity_publisher(h: &mut TuiTestHarness) -> (PathBuf, PathBuf) {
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
    (store, published)
}

#[test]
#[parallel]
fn cli_session_attach_preserves_pi_identity_after_detach_and_daemon_restart() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_attach_capture");
    h.stop_daemon_on_drop();
    let (store, published) = install_pi_identity_publisher(&mut h);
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
    let target = session_target(&id, title);
    let window = format!("{target}:");
    let original = split_decoy(&h, &window);
    let exit = h.home_path().join("attach-exit");
    attach_from_pty(&h, &id, &exit);
    wait_attached(&h, &target);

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
    assert_eq!(pane_identity(&h, &window), original);
}
