//! Native OMP fork dispatch through `omp --fork`, with identity published by a
//! declared OMP plugin through the pane-scoped hook sidecar.
//!
//! Core does not read an OMP conversation out of the pane, so the parent and
//! child ids here come from the sidecar the declaration's extension writes.
//! What this file covers is the fork launch itself: the one-shot intent becomes
//! `omp --resume <parent> --fork`, the published child id settles the fork, and
//! a restart does not fork again.

use std::collections::BTreeSet;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serial_test::parallel;

use crate::harness::{
    app_dir_in, install_path_preserving_test_shell, require_tmux, session_by_title, wait_until,
    write_executable, TuiTestHarness,
};

const PARENT_ID: &str = "019342ab-1234-7def-8901-aaaaaaaaaaaa";
const CHILD_ID: &str = "019342ab-1234-7def-8901-bbbbbbbbbbbb";
/// A positional OMP word the fork's launch sends as a turn.
const FORK_PROMPT: &str = "start on the fork bug";

/// The declared plugin whose extension publishes the conversation id. A
/// reserved-namespace id is what `--dev` admits without verification.
const PLUGIN_ID: &str = "aoe.omp";

const PLUGIN_MANIFEST: &str = r#"
id = "aoe.omp"
name = "OMP"
version = "1.0.0"
api_version = 34

[[agent_integrations]]
tool = "omp"
command = "omp"

[agent_integrations.launch.resume]
kind = "flag"
flag = "--resume"

[agent_integrations.launch.capture]
backend = "extension_sidecar"
host = "pane_scoped"
sandbox = "pane_scoped"
"#;

/// A fake `omp` that keeps the store contract AoE relies on: a fresh launch
/// creates a session, `--fork <id>` copies that session from `--session-dir`
/// into a new one there, and `--resume <id>` reopens it. Like the plugin's own
/// extension, it publishes the conversation id for its launch into the hook
/// sidecar. Each launch records its argv.
fn install_fake_omp(h: &mut TuiTestHarness, project: &Path) {
    let bin = h.install_path_command("omp");
    install_path_preserving_test_shell(h, &bin);
    let script = r#"#!/bin/sh
set -eu
[ "${1-}" = --help ] && exit 0
launches="$HOME/omp-launches"
mkdir -p "$launches"
printf '%s\n' "$@" > "$launches/$$.tmp"
store="$HOME/.omp/agent"
dir="$store/sessions/home-project"
fork= resume=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --fork) fork="$2"; shift ;;
    --resume) resume="$2"; shift ;;
    --session-dir) dir="$2"; shift ;;
  esac
  shift
done
mkdir -p "$dir" "$store/terminal-sessions"
if [ -n "$resume" ]; then
  file=$(ls "$dir"/*_"$resume".jsonl)
  sid="$resume"
else
  parent=
  if [ -n "$fork" ]; then
    parent=$(ls "$dir"/*_"$fork".jsonl)
    sid=CHILD
  else
    sid=PARENT
  fi
  file="$dir/2026-08-05T00-00-00-000Z_$sid.jsonl"
  printf '{"type":"title","v":1,"title":"Fake OMP fork","source":"user","updatedAt":"2026-08-05T00:00:00.000Z","pad":""}\n' > "$file"
  printf '{"type":"session","version":3,"id":"%s","timestamp":"2026-08-05T00:00:00.000Z","cwd":"%s","parentSession":"%s"}\n' "$sid" CWD "$fork" >> "$file"
  if [ -n "$parent" ]; then
    tail -n +3 "$parent" >> "$file"
  else
    printf '{"type":"message","id":"saved-message","message":{"role":"user","content":[{"type":"text","text":"saved parent context"}]}}\n' >> "$file"
  fi
fi
tty_path=$(tty)
terminal_id=$(printf '%s' "${tty_path#/dev/}" | tr '/' '-')
printf '%s\n%s\n' CWD "$file" > "$store/terminal-sessions/$terminal_id"
printf '%s' "$sid" > "$launches/confirmed"
mv "$launches/$$.tmp" "$launches/$$.argv"
exec sleep 300
"#.replace("CHILD", CHILD_ID)
        .replace("PARENT", PARENT_ID)
        .replace("CWD", project.to_str().expect("UTF-8 project path"));
    write_executable(&bin.join("omp"), &script);
}

/// Install the declared plugin and grant its manifest, which is what makes the
/// launch resolve through the declaration rather than the bundled OMP reader.
fn install_declared_omp_plugin(h: &TuiTestHarness) {
    let plugin = app_dir_in(h.home_path()).join("plugins").join(PLUGIN_ID);
    std::fs::create_dir_all(&plugin).expect("create plugin directory");
    std::fs::write(plugin.join("aoe-plugin.toml"), PLUGIN_MANIFEST).expect("write manifest");

    let config_path = app_dir_in(h.home_path()).join("config.toml");
    let mut doc = std::fs::read_to_string(&config_path)
        .unwrap_or_default()
        .parse::<toml_edit::DocumentMut>()
        .expect("parse config.toml");
    let mut grant = toml_edit::Table::new();
    grant.insert(
        "manifest_hash",
        toml_edit::value(aoe_plugin_api::PluginManifest::hash_bytes(
            PLUGIN_MANIFEST.as_bytes(),
        )),
    );
    grant.insert("granted_at", toml_edit::value("2026-01-01T00:00:00Z"));
    let mut entry = toml_edit::Table::new();
    // A reserved-namespace id is only loadable as a local dev plugin.
    entry.insert("dev", toml_edit::value(true));
    entry.insert("source", toml_edit::value("local"));
    entry.insert("grant", toml_edit::Item::Table(grant));
    doc["plugins"][PLUGIN_ID] = toml_edit::Item::Table(entry);
    std::fs::write(config_path, doc.to_string()).expect("write config.toml");
}

/// Wait for the one launch not in `seen`, record it there, and return its argv.
fn next_launch(h: &TuiTestHarness, seen: &mut BTreeSet<PathBuf>) -> Vec<String> {
    let record = wait_until(Duration::from_secs(20), Duration::from_millis(50), || {
        let new: Vec<PathBuf> = std::fs::read_dir(h.home_path().join("omp-launches"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "argv"))
            .filter(|path| !seen.contains(path))
            .collect();
        match new.as_slice() {
            [record] => Ok(record.clone()),
            _ => Err(format!("expected one new OMP launch, got {new:?}")),
        }
    });
    let argv = std::fs::read_to_string(&record)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    seen.insert(record);
    argv
}

fn flag_value<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

/// Publish the id the launch confirmed into the sidecar its execution recorded,
/// the way the plugin's extension does once the provider starts.
///
/// The per-instance hook directory is the extension's to create, and it has to
/// carry the guard's `0o700` mode for AoE to read it back. Returns the hook
/// directory so the caller can sweep it, since the harness only owns `$HOME`.
fn publish_confirmed_id(h: &TuiTestHarness, title: &str) -> (String, PathBuf) {
    let sessions = h.read_sessions();
    let active = &session_by_title(&sessions, title)["active_execution"];
    let launch = active["launch_id"].as_str().expect("recorded launch id");
    let sidecar = PathBuf::from(
        active["capture"]["Hooks"]
            .as_str()
            .expect("the declaration publishes through the hook sidecar"),
    );
    assert_eq!(
        sidecar.file_name().and_then(|name| name.to_str()),
        Some(format!("session_id.{launch}").as_str()),
        "the sidecar names this launch"
    );
    let dir = sidecar.parent().expect("sidecar has an instance dir");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .expect("create the hook sidecar directory");
    let confirmed = std::fs::read_to_string(h.home_path().join("omp-launches/confirmed"))
        .expect("the launch confirms its conversation id");
    std::fs::write(&sidecar, &confirmed).expect("publish the conversation id");
    (confirmed, dir.to_path_buf())
}

/// The hook directories a test created, swept on drop because they live under
/// `/tmp/aoe-hooks-<euid>` rather than the harness tempdir.
struct HookDirs(Vec<PathBuf>);

impl HookDirs {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn keep(&mut self, dir: PathBuf) {
        self.0.push(dir);
    }
}

impl Drop for HookDirs {
    fn drop(&mut self) {
        for dir in &self.0 {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Wait for the sidecar publication to bind `sid` to `title`, which is also
/// what settles a pending fork.
fn wait_for_published_id(h: &TuiTestHarness, title: &str, sid: &str) {
    wait_until(Duration::from_secs(20), Duration::from_millis(50), || {
        let sessions = h.try_read_sessions();
        let row = session_by_title(&sessions, title);
        let bound = row["agent_session_id"].as_str() == Some(sid);
        let settled = row.get("resume_intent").is_none();
        (bound && settled)
            .then_some(())
            .ok_or_else(|| format!("{title} never bound the published id {sid}: {row}"))
    });
}

#[test]
#[parallel]
fn omp_fork_dispatches_the_native_flag_and_does_not_fork_again_on_restart() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("omp_fork_restart");
    let project = h.project_path();
    install_fake_omp(&mut h, &project);
    install_declared_omp_plugin(&h);
    let mut hooks = HookDirs::new();

    h.run_cli_ok(&[
        "add",
        project.to_str().unwrap(),
        "--tool",
        "omp",
        "-t",
        "OmpParent",
    ]);
    h.run_cli_ok(&["session", "start", "OmpParent"]);
    let mut seen = BTreeSet::new();
    next_launch(&h, &mut seen);
    let (published_parent, parent_hooks) = publish_confirmed_id(&h, "OmpParent");
    assert_eq!(published_parent, PARENT_ID);
    hooks.keep(parent_hooks);
    h.run_cli_ok(&["session", "show", "OmpParent"]);
    wait_for_published_id(&h, "OmpParent", PARENT_ID);
    let published =
        session_by_title(&h.read_sessions(), "OmpParent")["agent_session_binding"].clone();
    assert!(
        published["execution"]["stores"]
            .as_array()
            .is_some_and(|stores| stores.is_empty()),
        "a sidecar launch records no store: {published}"
    );

    h.run_cli_ok(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "OmpChild",
        "--fork-from",
        "OmpParent",
        "--extra-args=--thinking low 'start on the fork bug'",
    ]);
    let sessions = h.read_sessions();
    let child = session_by_title(&sessions, "OmpChild");
    assert_eq!(child["tool"], "omp");
    assert_eq!(child["resume_intent"]["kind"], "Fork");

    h.run_cli_ok(&["session", "start", "OmpChild"]);
    let fork = &next_launch(&h, &mut seen);
    assert_eq!(flag_value(fork, "--fork"), Some(PARENT_ID));
    // The parent's conversation never received this turn, so the fork sends it.
    assert!(
        fork.iter().any(|arg| arg == FORK_PROMPT),
        "the first fork launch sends the new turn: {fork:?}"
    );
    assert!(
        fork.windows(2).any(|pair| pair == ["--thinking", "low"]),
        "flags survive the fork: {fork:?}"
    );
    assert!(
        session_by_title(&h.read_sessions(), "OmpChild")
            .get("resume_intent")
            .is_some_and(|intent| intent["kind"] == "Fork"),
        "a minting fork stays pending until the plugin publishes its child"
    );

    // The plugin's extension publishes the child's conversation id, and that
    // publication binds the fork to its child.
    let (published_child, child_hooks) = publish_confirmed_id(&h, "OmpChild");
    assert_eq!(published_child, CHILD_ID);
    hooks.keep(child_hooks);
    h.run_cli_ok(&["session", "show", "OmpChild"]);
    wait_for_published_id(&h, "OmpChild", CHILD_ID);

    h.run_cli_ok(&["session", "stop", "OmpChild"]);
    assert_eq!(
        session_by_title(&h.read_sessions(), "OmpChild")["agent_session_id"],
        CHILD_ID
    );

    h.run_cli_ok(&["session", "start", "OmpChild"]);
    let restart = &next_launch(&h, &mut seen);
    assert_eq!(flag_value(restart, "--resume"), Some(CHILD_ID));
    assert_eq!(
        flag_value(restart, "--fork"),
        None,
        "a restarted child must not fork the parent again"
    );
    // The resumed conversation already received the turn the fork sent.
    assert!(
        !restart.iter().any(|arg| arg == FORK_PROMPT),
        "the resumed child must not send its startup turn again: {restart:?}"
    );
    assert!(
        restart.windows(2).any(|pair| pair == ["--thinking", "low"]),
        "flags survive the restart: {restart:?}"
    );

    assert_eq!(
        session_by_title(&h.read_sessions(), "OmpParent")["agent_session_binding"],
        published,
        "the fork must leave the parent's binding alone"
    );
}
