//! CLI coverage for store-backed OpenCode forks.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::OptionalExtension;
use serial_test::parallel;

use crate::harness::{require_python3, require_tmux, session_by_title, TuiTestHarness};

const PARENT: &str = "OpencodeForkParent";
const CHILD: &str = "OpencodeForkChild";
const PARENT_ID: &str = "ses_11111111111111111111111111aaaa";
const CHILD_ID: &str = "ses_22222222222222222222222222bbbb";

/// The JSON body the store answers both routes with. The store mints the child,
/// and AoE reads it back out of `data.id`. It carries no line breaks, so it can
/// be handed to the listener as an argument.
fn child_body() -> String {
    format!(r#"{{"data":{{"id":"{CHILD_ID}"}}}}"#)
}
fn declare_host_environment(h: &TuiTestHarness, entries: &[String]) {
    let path = crate::harness::app_dir_in(h.home_path()).join("config.toml");
    let seeded = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!(
            "environment = {}\n{seeded}",
            serde_json::to_string(entries).unwrap()
        ),
    )
    .unwrap();
}

fn server_program() -> String {
    r#"import base64, json, os, sqlite3, sys
from http.server import BaseHTTPRequestHandler, HTTPServer

class Handler(BaseHTTPRequestHandler):
    def authorized(self):
        expected = 'Basic ' + base64.b64encode(('opencode:' + os.environ['OPENCODE_PASSWORD']).encode()).decode()
        if self.headers.get('Authorization') == expected:
            return True
        self.send_error(401)
        return False

    def reply_body(self):
        encoded = json.dumps(body).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(encoded)))
        self.send_header('Connection', 'close')
        self.end_headers()
        self.wfile.write(encoded)

    def do_GET(self):
        if self.authorized():
            self.reply_body()

    def do_POST(self):
        if not self.authorized():
            return
        self.rfile.read(int(self.headers.get('Content-Length', '0')))
        parent = self.path.split('/')[-2]
        print('fork request:', parent, file=sys.stderr, flush=True)
        if mode == 'parent':
            body['data']['id'] = parent
        elif mode != 'missing':
            with sqlite3.connect(os.environ['OPENCODE_DB']) as database:
                directory = database.execute('SELECT directory FROM session_v2 WHERE id=?', (parent,)).fetchone()[0]
                table = 'session' if mode == 'inactive' else 'session_v2'
                if mode == 'inactive':
                    database.execute('CREATE TABLE session AS SELECT * FROM session_v2 WHERE 0')
                if mode == 'wrong-cwd': directory = os.path.dirname(directory)
                if mode == 'relative': directory = '.'
                workspace = 'remote' if mode == 'workspace' else None
                database.execute('INSERT INTO ' + table + ' (id,project_id,directory,workspace_id,slug,version) SELECT ?,project_id,?,?,slug,version FROM session_v2 WHERE id=?', (body['data']['id'], directory, workspace, parent))
            print('persisted child:', body['data']['id'], file=sys.stderr, flush=True)
        self.reply_body()

if __name__ == '__main__':
    body = json.loads(sys.argv[2])
    mode = os.environ.get('AOE_FORK_FIXTURE_ROW', 'persisted')
    HTTPServer(('127.0.0.1', int(sys.argv[1])), Handler).serve_forever()
"#.to_string()
}

/// The fake agent. `listener` is the path of the server program to run in the
/// `serve` branch; without it the agent answers `--help` and nothing else, which
/// is what the refusal case needs.
fn fake_script(
    log: &Path,
    launch_log: &Path,
    listener: Option<&Path>,
    body: &str,
    python: &str,
) -> String {
    let mut s = String::from("#!/bin/sh\n");
    s.push_str(&format!(
        "log='{}'\nlaunch='{}'\n",
        log.display(),
        launch_log.display()
    ));
    s.push_str("printf '%s\\n' \"$*\" >> \"$log\"\n");
    // The last non-probe invocation records the pane's actual launch.
    s.push_str(
        "if [ \"$1\" = \"--version\" ]; then printf '%s\\n' 'opencode v2.0.24'; exit 0; fi\n",
    );
    s.push_str("printf '%s ' \"$0\" \"$@\" > \"$launch\"\n");
    s.push_str("if [ \"$1\" = \"--help\" ]; then\n");
    s.push_str("  printf 'FLAGS\\n  --auto  approve\\n  --session, -s string  Session ID\\n'\n  exit 0\nfi\n");
    if let Some(listener) = listener {
        s.push_str("if [ \"$1\" = \"serve\" ]; then\n");
        // AoE names the endpoint with `--port N`; nothing else carries it.
        s.push_str("  port=''; while [ $# -gt 0 ]; do\n    if [ \"$1\" = \"--port\" ]; then port=\"$2\"; fi\n    shift\n  done\n");
        s.push_str("  [ -z \"$port\" ] && exit 1\n");
        s.push_str(&format!(
            "  exec '{}' '{}' \"$port\" '{}' >> \"$log.err\" 2>&1\n",
            python,
            listener.display(),
            body
        ));
        s.push_str("fi\n");
    }
    s.push_str("exec sleep 30\n");
    s
}

/// The serve child runs with a cleared environment rebuilt from the session
/// config, so the interpreter is named by absolute path rather than found
/// through a `PATH` the launch does not pass on.
fn interpreter() -> String {
    which::which("python3")
        .expect("python3 is required to host the fake store server")
        .display()
        .to_string()
}

fn install_fake_opencode(h: &mut TuiTestHarness, serve: bool) -> PathBuf {
    let bin = h.install_path_command("opencode");
    let log = h.home_path().join("fake-opencode.log");
    let listener = if serve {
        let path = h.home_path().join("fake-opencode-server.py");
        fs::write(&path, server_program()).expect("write fake server");
        Some(path)
    } else {
        None
    };
    let launch_log = h.home_path().join("fake-opencode-launch.log");
    let script = fake_script(
        &log,
        &launch_log,
        listener.as_deref(),
        &child_body(),
        &interpreter(),
    );
    let path = bin.join("opencode");
    fs::write(&path, script).expect("write fake opencode");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake opencode");
    }
    log
}

/// Waits for the launch line, which is what the stub last wrote once the
/// ephemeral server has been reaped and stopped writing.
fn wait_for_launch(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let contents = fs::read_to_string(path).unwrap_or_default();
        // The stub records `<path> <argv...>`, so the generation probe line ends
        // in --help and the ephemeral server's names serve. Neither is the launch.
        let last = contents.trim();
        if !last.is_empty() && !last.contains("serve") && !last.ends_with("--help") {
            return last.to_string();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the launch"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for(path: &Path, want: &str, what: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let contents = fs::read_to_string(path).unwrap_or_default();
        if contents.lines().any(|line| line.starts_with(want)) {
            return contents;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct StopSessionsOnDrop<'a> {
    h: &'a TuiTestHarness,
}

impl Drop for StopSessionsOnDrop<'_> {
    fn drop(&mut self) {
        for title in [CHILD, PARENT] {
            let _ = self.h.run_cli(&["session", "stop", title]);
        }
    }
}

/// Pin the real SQLite store and seed only the parent. The server mints its child.
fn seed_store(h: &TuiTestHarness) -> String {
    // AoE compares canonical paths and the harness project sits under a
    // temporary directory that may carry a symlink.
    let project = fs::canonicalize(h.project_path()).expect("canonicalize project");
    let data = h.home_path().join("opencode-data");
    fs::create_dir_all(&data).expect("create opencode data dir");
    let database = data.join("opencode.db");
    let connection = rusqlite::Connection::open(&database).expect("create opencode store");
    let schema = "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, \
         workspace_id TEXT, parent_id TEXT, fork_session_id TEXT, fork_boundary TEXT, \
         slug TEXT NOT NULL, directory TEXT NOT NULL, path TEXT, title TEXT, \
         version TEXT NOT NULL, share_url TEXT, metadata TEXT, cost REAL, agent TEXT, \
         model TEXT, time_created INTEGER, time_updated INTEGER)";
    let seed = format!(
        "INSERT INTO session_v2 (id, project_id, directory, slug, version, time_created, time_updated)\
         VALUES ('{PARENT_ID}', 'p1', '{}', 'p', '2.0.22', 0, 0)",
        project.display()
    );
    connection
        .execute_batch(&format!("{schema}; {seed}"))
        .expect("seed the parent conversation");
    database.display().to_string()
}

/// The store mints the child, the launch opens that child, and the flag 2.x
/// refuses never reaches the command line.
#[test]
#[parallel]
fn opencode_store_fork_opens_the_child_the_store_minted() {
    require_tmux!();
    require_python3!();

    let mut h = TuiTestHarness::new("opencode_store_fork");
    let database = seed_store(&h);
    h.set_env("OPENCODE_DB", &database);
    let log_path = install_fake_opencode(&mut h, true);
    let launch_log = h.home_path().join("fake-opencode-launch.log");
    let project = h.project_path();

    h.run_cli_ok(&[
        "add",
        project.to_str().unwrap(),
        "--cmd",
        "opencode",
        "-t",
        PARENT,
    ]);
    h.run_cli_ok(&["session", "set-session-id", PARENT, PARENT_ID]);
    let _cleanup = StopSessionsOnDrop { h: &h };

    // A fork is created by the command, not by starting a session that already
    // holds a conversation id.
    let add = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "--cmd",
        "opencode",
        "-t",
        CHILD,
        "--fork-from",
        PARENT,
        "--launch",
    ]);
    let stderr = String::from_utf8_lossy(&add.stderr);
    let logged = fs::read_to_string(&log_path).unwrap_or_default();
    let server_stderr = fs::read_to_string(log_path.with_extension("log.err")).unwrap_or_default();
    assert!(
        add.status.success(),
        "aoe add --fork-from --launch failed:\n{stderr}\nagent argv log:\n{logged}\nserver stderr:\n{server_stderr}"
    );

    let invocations = wait_for(&log_path, "serve", "the ephemeral server spawn");
    let serve = invocations
        .lines()
        .find(|line| line.starts_with("serve"))
        .expect("a serve invocation was logged");
    assert!(
        serve.contains("--port"),
        "the server must be asked for the endpoint it serves on; argv: {serve:?}"
    );
    // The stub is overwritten on every call, so what survives once the server
    // has been reaped is the launch itself.
    let launch = wait_for_launch(&launch_log);
    assert!(
        !launch.contains("--fork"),
        "OpenCode 2.x rejects the root --fork flag; launch argv: {launch:?}"
    );
    assert!(
        !launch.contains(PARENT_ID),
        "the fork must not reopen the parent; launch argv: {launch:?}"
    );
    assert!(
        launch.contains(CHILD_ID),
        "the launch must open the child the store minted; launch argv: {launch:?}"
    );
    // The committed row must retain both the reusable child and its live store route.
    let child = h
        .read_sessions()
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["title"] == CHILD))
        .cloned()
        .expect("the child row");
    assert_eq!(
        child["agent_session_id"], CHILD_ID,
        "the row must carry the child the store minted: {child}"
    );
    assert!(
        child.get("resume_intent").is_none(),
        "the fork intent must be resolved once the child is adopted: {child}"
    );
    assert_eq!(
        child["active_execution"]["binding"]["agent"], "opencode",
        "{child}"
    );
    assert!(
        child["active_execution"]["binding"]["stores"]
            .as_array()
            .is_some_and(|stores| stores
                .iter()
                .any(|store| store.as_str() == Some(database.as_str()))),
        "the fork lost its live database route: {child}"
    );
}

#[test]
#[parallel]
fn opencode_store_fork_rejects_an_unattested_child_without_adoption() {
    require_tmux!();
    require_python3!();
    for case in [
        "missing",
        "inactive",
        "wrong-cwd",
        "relative",
        "workspace",
        "parent",
    ] {
        let mut h = TuiTestHarness::new("opencode_fork_invalid_child");
        let database = seed_store(&h);
        h.set_env("OPENCODE_DB", &database);
        declare_host_environment(&h, &[format!("AOE_FORK_FIXTURE_ROW={case}")]);
        let log = install_fake_opencode(&mut h, true);
        h.run_cli_ok(&[
            "add",
            h.project_path().to_str().unwrap(),
            "--cmd",
            "opencode",
            "-t",
            PARENT,
        ]);
        h.run_cli_ok(&["session", "set-session-id", PARENT, PARENT_ID]);
        h.run_cli_ok(&[
            "add",
            h.project_path().to_str().unwrap(),
            "--cmd",
            "opencode",
            "-t",
            CHILD,
            "--fork-from",
            PARENT,
        ]);
        let _cleanup = StopSessionsOnDrop { h: &h };
        let before = h.read_sessions();
        let start = h.run_cli(&["session", "start", CHILD]);
        let stderr = String::from_utf8_lossy(&start.stderr);
        let fixture_stderr =
            fs::read_to_string(format!("{}.err", log.display())).unwrap_or_default();
        assert!(
            !start.status.success(),
            "{case}: {stderr}\nfixture:\n{fixture_stderr}"
        );
        let connection = rusqlite::Connection::open(&database).unwrap();
        let active_child: Option<(String, Option<String>)> = connection
            .query_row(
                "SELECT directory,workspace_id FROM session_v2 WHERE id=?",
                [CHILD_ID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .unwrap();
        let project = fs::canonicalize(h.project_path()).unwrap();
        let expected = match case {
            "wrong-cwd" => Some((
                project.parent().unwrap().to_string_lossy().into_owned(),
                None,
            )),
            "relative" => Some((".".to_string(), None)),
            "workspace" => Some((
                project.to_string_lossy().into_owned(),
                Some("remote".to_string()),
            )),
            _ => None,
        };
        assert_eq!(active_child, expected, "{case}: {fixture_stderr}");
        if case == "inactive" {
            let inactive_directory: String = connection
                .query_row(
                    "SELECT directory FROM session WHERE id=?",
                    [CHILD_ID],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(inactive_directory, project.to_string_lossy());
        }
        let after = h.read_sessions();
        for title in [PARENT, CHILD] {
            let old = session_by_title(&before, title);
            let new = session_by_title(&after, title);
            for key in [
                "agent_session_id",
                "agent_session_binding",
                "resume_intent",
                "resume_binding",
            ] {
                assert_eq!(old.get(key), new.get(key), "{case}: {title} changed {key}");
            }
            assert!(new.get("active_execution").is_none(), "{case}: {new}");
        }
        let calls = fs::read_to_string(log).unwrap();
        assert!(
            calls.lines().any(|line| line.starts_with("serve ")),
            "{case}: {calls}"
        );
        assert!(
            calls
                .lines()
                .all(|line| line == "--help" || line == "--version" || line.starts_with("serve ")),
            "{case}: a refused child reached the pane: {calls}"
        );
        assert!(
            !h.tmux()
                .arg("has-session")
                .output()
                .unwrap()
                .status
                .success(),
            "{case}: a refused child opened a pane"
        );
    }
}
