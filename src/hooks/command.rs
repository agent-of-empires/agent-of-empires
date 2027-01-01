//! Shell commands AoE installs as agent hooks, and recognition of them.

use std::borrow::Cow;

use crate::agents::{HookIdentityField, HookStatus};
use crate::session::environment::shell_escape_script_word;

use super::{dir_guard, HookInstallTarget};

/// `concat!` only accepts literals, so the marker is a macro shared by the constants below.
macro_rules! aoe_hook_marker {
    () => {
        "aoe-hooks"
    };
}

/// Fixed base inside the single-tenant sandbox; the host bind-mounts the
/// canonical `dir_guard::hook_base_path()/<id>` onto `<this>/<id>`.
pub const HOOK_STATUS_BASE_IN_CONTAINER: &str = concat!("/tmp/", aoe_hook_marker!());

const AOE_HOOK_MARKER: &str = aoe_hook_marker!();

/// Every emitter ends with `exit 0 # aoe-hooks`; the `0 ` binds the match to
/// that trailer rather than a `# aoe-hooks` inside user text.
const AOE_HOOK_TRAILING_SENTINEL: &str = concat!("0 # ", aoe_hook_marker!());

/// Legacy emitters without the trailer bake this path; a user script would
/// have expanded `$AOE_INSTANCE_ID`.
const AOE_HOOK_PATH_SENTINEL: &str = concat!(aoe_hook_marker!(), "/$AOE_INSTANCE_ID");

/// Whether `cmd` was emitted by AoE (current or legacy form).
pub(super) fn is_aoe_hook_command(cmd: &str) -> bool {
    let trimmed_tail = cmd.trim_end_matches(|c: char| c == '\'' || c == '"' || c.is_whitespace());
    trimmed_tail.ends_with(AOE_HOOK_TRAILING_SENTINEL) || cmd.contains(AOE_HOOK_PATH_SENTINEL)
}

/// Whether a JSON hook entry's `command` is AoE's.
pub(super) fn json_command_is_aoe(entry: &serde_json::Value) -> bool {
    entry
        .get("command")
        .and_then(serde_json::Value::as_str)
        .is_some_and(is_aoe_hook_command)
}

fn hook_base_for_target(target: HookInstallTarget) -> String {
    match target {
        HookInstallTarget::Host => dir_guard::hook_base_path().display().to_string(),
        HookInstallTarget::Sandbox => HOOK_STATUS_BASE_IN_CONTAINER.to_string(),
    }
}

/// Command writing `status` to the instance's status file. It must always
/// exit 0: a failing hook blocks the agent's tool calls.
pub(crate) fn hook_command(status: &str, target: HookInstallTarget) -> String {
    hook_command_with_base(status, &hook_base_for_target(target), target)
}

/// The status writer for one event. `waiting_tools` adds the tool gate when it can change the
/// outcome (it only ever rewrites to `waiting`). `publisher` is the agent whose config fires the
/// hook: events from another agent's pane are dropped ([`publisher_guard`]), and Claude's also
/// those from another conversation ([`session_binding_guard`]).
pub(crate) fn status_command_for_event(
    status: HookStatus,
    waiting_tools: &[String],
    target: HookInstallTarget,
    publisher: Option<&str>,
) -> String {
    let waiting_tools = if status == HookStatus::Waiting {
        &[]
    } else {
        waiting_tools
    };
    status_command_with_base(
        status.as_str(),
        waiting_tools,
        publisher,
        &hook_base_for_target(target),
        target,
    )
}

/// Skips the write when the pane has published a `session_id` and stdin names another one. Claude's
/// background daemon starts from whichever pane needs it first and hands that pane's `AOE_*` env to
/// every conversation it runs, so their hooks arrive here carrying a foreign `session_id`. The
/// sidecar is trustworthy because `aoe __extract-session-id` refuses daemon workers. A missing or
/// malformed sidecar keeps the write, and so does a payload that is not compact JSON, which Claude
/// emits.
fn session_binding_guard(bound: bool) -> String {
    let leaf =
        "L=session_id; [ -z \"${AOE_SESSION_SOURCE:-}\" ] || L=\"session_id.$AOE_SESSION_SOURCE\"; ";
    let mut read = format!(
        "SID=; {leaf}\
         case \"$L\" in *[!0-9a-z._-]*) ;; *) {{ read SID < \"$D/$L\"; }} 2>/dev/null ;; esac; "
    );
    if bound {
        read.push_str(
            "case \"$SID\" in \"\"|-*|*[!0-9a-zA-Z._-]*) ;; \
             *) [ \"${#SID}\" -gt 256 ] || case \"$IN\" in *\\\"session_id\\\":\\\"$SID\\\"*) ;; *) exit 0 ;; esac ;; esac; ",
        );
    }
    read
}

/// Exits when the pane runs another agent than `publisher`: Grok runs Claude's and Cursor's hooks
/// after its own, and a nested agent inherits the pane's `AOE_*` environment. A pane an earlier
/// release launched under a retired name is the publisher's too, and one that names no agent keeps
/// the write.
fn publisher_guard(publisher: Option<&str>) -> String {
    publisher.map_or_else(String::new, |name| {
        let names = or_equals_any("$AOE_AGENT_BIN", &publisher_names(name));
        format!("[ -z \"${{AOE_AGENT_BIN:-}}\" ]{names} || exit 0; ")
    })
}

/// The publisher's binary and the names earlier releases launched it as.
fn publisher_names(publisher: &str) -> Vec<&str> {
    std::iter::once(publisher)
        .chain(crate::agents::retired_binaries(publisher).iter().copied())
        .collect()
}

/// Quotes only what is not a bare name, so the built-in agents' installed text stays the same.
fn or_equals_any(value: &str, names: &[&str]) -> String {
    names
        .iter()
        .map(|name| {
            let quote = installable_publisher(Some(name)).map_or("\"", |_| "");
            format!(" || [ \"{value}\" = {quote}{name}{quote} ]")
        })
        .collect()
}

/// Matches the compact `"tool_name":"X"` bytes, which an escaped mention inside a JSON string
/// value cannot produce.
fn status_command_with_base(
    status: &str,
    waiting_tools: &[String],
    publisher: Option<&str>,
    base: &str,
    target: HookInstallTarget,
) -> String {
    let bound = publisher == Some("claude");
    let owner = publisher_guard(status_publisher(publisher));
    let read_stdin = if bound || !waiting_tools.is_empty() {
        "IN=$(cat 2>/dev/null); "
    } else {
        ""
    };
    let guard = if bound || matches!(target, HookInstallTarget::Host) {
        session_binding_guard(bound)
    } else {
        String::new()
    };
    let write = if waiting_tools.is_empty() {
        format!("S={status}; printf {status} > \"$D/status\" 2>/dev/null; ")
    } else {
        let patterns: Vec<String> = waiting_tools
            .iter()
            .map(|tool| format!("*\\\"tool_name\\\":\\\"{tool}\\\"*"))
            .collect();
        format!(
            "S={status}; case \"$IN\" in {patterns}) S=waiting ;; esac; \
             printf %s \"$S\" > \"$D/status\" 2>/dev/null; ",
            patterns = patterns.join("|")
        )
    };
    let qualified_write = if matches!(target, HookInstallTarget::Host) {
        "case \"${AOE_SESSION_SOURCE:-}\" in \"\"|*[!0-9a-f-]*) ;; \
         *) case \"$SID\" in \"\"|-*|*[!0-9a-zA-Z._-]*) ;; \
         *) if [ \"${#SID}\" -le 256 ]; then \
         printf \"%s|%s\" \"$SID\" \"$S\" > \"$D/status.$AOE_SESSION_SOURCE\" 2>/dev/null; \
         fi ;; esac ;; esac; "
    } else {
        ""
    };
    hook_command_with_write(
        &format!("{read_stdin}{owner}{guard}{write}{qualified_write}"),
        base,
        target,
    )
}

fn hook_command_with_base(status: &str, base: &str, target: HookInstallTarget) -> String {
    status_command_with_base(status, &[], None, base, target)
}

/// Host commands check the base's mode and owner (the Rust `dir_guard` is the
/// authoritative gate); sandbox commands skip the uid check because the
/// container uid is unpredictable and the bind source was validated host-side.
fn hook_command_with_write(write: &str, base: &str, target: HookInstallTarget) -> String {
    let (parent_check, owner_recheck) = match target {
        // `mkdir -p $B` recovers from a /tmp reaper. It relies on /tmp's sticky
        // bit; re-audit if the base ever moves out of /tmp.
        HookInstallTarget::Host => (
            "\
             mkdir -p \"$B\" 2>/dev/null || exit 0; \
             LS=$(LC_ALL=C ls -ldn \"$B\" 2>/dev/null) || exit 0; \
             set -- $LS; M=\"$1\"; \
             case \"$M\" in drwx------|drwx------.|drwx------+|drwx------@) ;; *) exit 0 ;; esac; \
             ME=$(id -u 2>/dev/null) || exit 0; \
             [ \"$3\" = \"$ME\" ] || exit 0; ",
            "[ \"$3\" = \"$ME\" ] || exit 0; ",
        ),
        HookInstallTarget::Sandbox => ("", ""),
    };
    let base = if !base.is_empty()
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
    {
        Cow::Borrowed(base)
    } else {
        // Quote the assignment value for the inner shell, then escape its quotes
        // for the outer single-quoted sh -c body.
        Cow::Owned(shell_escape_script_word(base).replace('\'', "'\\''"))
    };
    format!(
        "sh -c 'unset IFS; set -f; umask 077; \
         [ -n \"$AOE_INSTANCE_ID\" ] || exit 0; \
         case \"$AOE_INSTANCE_ID\" in *[!0-9a-zA-Z_-]*) exit 0 ;; esac; \
         B={base}; {parent_check}\
         D=\"$B/$AOE_INSTANCE_ID\"; \
         mkdir -p \"$D\" 2>/dev/null; \
         LS=$(LC_ALL=C ls -ldn \"$D\" 2>/dev/null) || exit 0; \
         set -- $LS; M=\"$1\"; \
         case \"$M\" in drwx------|drwx------.|drwx------+|drwx------@) ;; *) exit 0 ;; esac; \
         {owner_recheck}\
         {write}\
         exit 0 # {AOE_HOOK_MARKER}'"
    )
}

/// Command extracting the top-level session id from the hook's stdin JSON into
/// the `session_id` sidecar. The host calls the pinned `aoe` binary; the
/// sandbox image has no `aoe`, so it uses `jq` and silently skips without it.
///
/// `publisher` is the binary of the agent whose config fires the hook. A nested agent of another
/// kind inherits the pane's `AOE_*` environment, so its hooks must not publish into the pane's
/// sidecar: both commands skip when `AOE_AGENT_BIN` names a different agent.
pub(crate) fn hook_command_session_id(
    target: HookInstallTarget,
    field: HookIdentityField,
    publisher: Option<&str>,
) -> String {
    let publisher = installable_publisher(publisher);
    match target {
        HookInstallTarget::Host => hook_command_session_id_host(field, publisher),
        HookInstallTarget::Sandbox => {
            hook_command_session_id_sandbox(HOOK_STATUS_BASE_IN_CONTAINER, field, publisher)
        }
    }
}

/// The `--field` value an identity hook extracts. Named here so the command
/// and the disclosure cannot drift apart.
pub(crate) fn identity_field_name(field: HookIdentityField) -> &'static str {
    match field {
        HookIdentityField::SessionId => "session-id",
        HookIdentityField::ConversationIdOrSessionId => "conversation-id-or-session-id",
        HookIdentityField::HermesForegroundSessionId => "hermes-foreground-session-id",
        HookIdentityField::RootConversationId => "root-conversation-id",
    }
}

/// The `--agent NAME` qualifier an identity command carries, empty when the
/// event declares no publisher. Named here so the command and the
/// disclosure cannot drift.
pub(crate) fn identity_publisher_arg(publisher: Option<&str>) -> String {
    installable_publisher(publisher).map_or_else(String::new, |name| format!(" --agent {name}"))
}

/// The command is a single-quoted `sh -c` body; a publisher outside this alphabet would need
/// quoting there and is dropped, as every built-in agent binary fits it.
fn installable_publisher(publisher: Option<&str>) -> Option<&str> {
    publisher.filter(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    })
}

/// A status-only plugin's command may launch any path, which double quotes carry unless it holds a
/// character special to them or to the body's single quotes. `launch_prefix` accepts none of those.
fn status_publisher(publisher: Option<&str>) -> Option<&str> {
    publisher.filter(|name| {
        !name.is_empty()
            && !name
                .chars()
                .any(|c| c.is_control() || matches!(c, '\'' | '"' | '\\' | '$' | '`'))
    })
}

fn hook_command_session_id_host(field: HookIdentityField, publisher: Option<&str>) -> String {
    let field = identity_field_name(field);
    let agent = identity_publisher_arg(publisher);
    format!(
        "sh -c '[ -n \"$AOE_INSTANCE_ID\" ] || exit 0; \
         [ -n \"$AOE_HOOK_BIN\" ] || exit 0; \
         [ -x \"$AOE_HOOK_BIN\" ] || exit 0; \
         \"$AOE_HOOK_BIN\" __extract-session-id --field {field}{agent} 2>/dev/null; exit 0 # {AOE_HOOK_MARKER}'"
    )
}

/// A second ancestor of the pane's agent marks a nested one, whose id must not replace the pane's;
/// with no launch pid in the container the walk runs to root. An ancestor is that agent by any name
/// its binary has had, by `AOE_AGENT_PROGRAM` as on the host, or by the file the launch resolved
/// (`AOE_AGENT_EXE`), which can be named otherwise: Claude's native install runs as its version.
fn hook_command_session_id_sandbox(
    base: &str,
    field: HookIdentityField,
    publisher: Option<&str>,
) -> String {
    let names = publisher.map_or_else(Vec::new, publisher_names);
    let publisher_guard = publisher_guard(publisher);
    // The guard above leaves only panes of this family, so its names need no look at the pane's.
    let family_names = if names.len() > 1 {
        or_equals_any("$A", &names)
    } else {
        String::new()
    };
    let selector = match field {
        HookIdentityField::SessionId => {
            r#"if (.session_id|type)=="string" then .session_id else empty end"#
        }
        HookIdentityField::ConversationIdOrSessionId => {
            r#"if (.conversation_id|type)=="string" then .conversation_id elif (.session_id|type)=="string" then .session_id else empty end"#
        }
        HookIdentityField::HermesForegroundSessionId => {
            r#"if (.extra.platform=="cli" or .extra.platform=="tui") and (.session_id|type)=="string" and (.session_id|test("^[0-9]{8}_[0-9]{6}_[0-9a-f]+$")) then .session_id else empty end"#
        }
        HookIdentityField::RootConversationId => {
            r#"if (.rootConversationId|type)=="string" then .rootConversationId else empty end"#
        }
    };
    format!(
        "sh -c 'unset IFS; set -f; umask 077; \
         [ -n \"$AOE_INSTANCE_ID\" ] || exit 0; \
         case \"$AOE_INSTANCE_ID\" in *[!0-9a-zA-Z_-]*) exit 0 ;; esac; \
         D=\"{base}/$AOE_INSTANCE_ID\"; mkdir -p \"$D\" 2>/dev/null; \
         LS=$(LC_ALL=C ls -ldn \"$D\" 2>/dev/null) || exit 0; \
         set -- $LS; M=\"$1\"; \
         case \"$M\" in drwx------|drwx------.|drwx------+|drwx------@) ;; *) exit 0 ;; esac; \
         {publisher_guard}B=\"${{AOE_AGENT_BIN:-}}\"; Q=\"${{AOE_AGENT_PROGRAM:-}}\"; E=\"${{AOE_AGENT_EXE:-}}\"; N=0; P=$PPID; \
         while {{ [ -n \"$B\" ] || [ -n \"$Q\" ] || [ -n \"$E\" ]; }} && [ \"${{P:-0}}\" -gt 0 ]; do \
         A=$(tr \"\\0\" \"\\n\" < /proc/$P/cmdline 2>/dev/null | head -n 1); \
         A=\"${{A##*/}}\"; \
         X=; [ -z \"$E\" ] || {{ X=$(readlink /proc/$P/exe 2>/dev/null); X=\"${{X% (deleted)}}\"; }}; \
         {{ {{ [ -n \"$B\" ] && [ \"$A\" = \"$B\" ]; }}{family_names} || {{ [ -n \"$Q\" ] && [ \"$A\" = \"$Q\" ]; }} || {{ [ -n \"$E\" ] && [ \"$X\" = \"$E\" ]; }}; }} && N=$((N + 1)); \
         P=$(sed -n \"s/^PPid:[[:space:]]*//p\" /proc/$P/status 2>/dev/null); \
         done; \
         [ \"$N\" -le 1 ] || exit 0; \
         command -v jq >/dev/null 2>&1 || exit 0; \
         SID=$(jq -r '\\''{selector}'\\'' 2>/dev/null); \
         case \"$SID\" in \"\"|-*|*[!0-9a-zA-Z._-]*) exit 0 ;; esac; \
         [ \"${{#SID}}\" -le 256 ] || exit 0; \
         L=session_id; \
         if [ -n \"${{AOE_SESSION_SOURCE+x}}\" ]; then \
         case \"$AOE_SESSION_SOURCE\" in ????????-????-????-????-????????????) ;; *) exit 0 ;; esac; \
         case \"$AOE_SESSION_SOURCE\" in *[!0-9a-f-]*) exit 0 ;; esac; \
         L=\"session_id.$AOE_SESSION_SOURCE\"; fi; \
         printf \"%s\" \"$SID\" > \"$D/.session_id.$$.tmp\" 2>/dev/null && mv \"$D/.session_id.$$.tmp\" \"$D/$L\" 2>/dev/null; \
         exit 0 # {AOE_HOOK_MARKER}'"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use tempfile::TempDir;

    fn tight_dir(path: &Path) -> PathBuf {
        std::fs::create_dir_all(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path.to_path_buf()
    }

    fn host_status_command(base: &Path) -> String {
        hook_command_with_base("running", base.to_str().unwrap(), HookInstallTarget::Host)
    }

    /// Runs `script` under `shell` with `AOE_INSTANCE_ID=id`, feeding `stdin`.
    fn run_hook(
        shell: impl AsRef<std::ffi::OsStr>,
        script: &str,
        id: &str,
        stdin: &str,
        configure: impl FnOnce(&mut Command),
    ) -> Output {
        let mut command = Command::new(shell);
        command
            .args(["-c", script])
            .env("AOE_INSTANCE_ID", id)
            .env_remove(crate::hooks::SESSION_SOURCE_ENV)
            .env_remove("AOE_AGENT_BIN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure(&mut command);
        let mut child = command.spawn().expect("spawn shell");
        // A hook that exits before reading stdin closes the pipe; agents ignore that too.
        if let Err(e) = child.stdin.take().unwrap().write_all(stdin.as_bytes()) {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "hook must exit 0: {output:?}");
        output
    }

    fn jq_available() -> bool {
        let present = Command::new("sh")
            .args(["-c", "command -v jq >/dev/null 2>&1"])
            .status()
            .is_ok_and(|s| s.success());
        if !present {
            crate::test_require::skip_or_fail("jq not on PATH");
        }
        present
    }

    fn shell_available(shell: &str) -> bool {
        let present = Command::new(shell)
            .args(["-c", "exit 0"])
            .status()
            .is_ok_and(|s| s.success());
        if !present {
            eprintln!("skipping: {shell} not available");
        }
        present
    }

    #[test]
    fn commands_carry_their_guards() {
        let host = hook_command_with_base("running", "/tmp/aoe-hooks", HookInstallTarget::Host);
        let sandbox = hook_command("running", HookInstallTarget::Sandbox);
        let sid_host =
            hook_command_session_id(HookInstallTarget::Host, HookIdentityField::SessionId, None);
        let sid_sandbox =
            hook_command_session_id_sandbox("/tmp/aoe-hooks", HookIdentityField::SessionId, None);
        let common = [
            "unset IFS",
            "set -f",
            "umask 077",
            "case \"$AOE_INSTANCE_ID\" in *[!0-9a-zA-Z_-]*) exit 0 ;; esac",
            "LC_ALL=C ls -ldn",
            "drwx------|drwx------.|drwx------+|drwx------@",
            "# aoe-hooks",
        ];
        let cases: [(&str, &str, Vec<&str>, Vec<&str>); 4] = [
            (
                "host status",
                &host,
                [
                    &common[..],
                    &[
                        "ME=$(id -u 2>/dev/null)",
                        "B=/tmp/aoe-hooks;",
                        "D=\"$B/$AOE_INSTANCE_ID\"",
                        "printf running > \"$D/status\"",
                    ],
                ]
                .concat(),
                vec![],
            ),
            (
                "sandbox status",
                &sandbox,
                [
                    &common[..],
                    &[
                        "B=/tmp/aoe-hooks;",
                        "D=\"$B/$AOE_INSTANCE_ID\"",
                        "printf running",
                    ],
                ]
                .concat(),
                vec!["ME=$(id -u", "[ \"$3\" = \"$ME\" ]", "/tmp/aoe-hooks-"],
            ),
            (
                "host session id",
                &sid_host,
                vec![
                    r#""$AOE_HOOK_BIN" __extract-session-id --field session-id"#,
                    r#"[ -n "$AOE_HOOK_BIN" ]"#,
                    r#"[ -x "$AOE_HOOK_BIN" ]"#,
                    "# aoe-hooks",
                ],
                vec!["command -v aoe", "grep -oE"],
            ),
            (
                "sandbox session id",
                &sid_sandbox,
                [
                    &common[..],
                    &[
                        "D=\"/tmp/aoe-hooks/$AOE_INSTANCE_ID\"",
                        "Q=\"${AOE_AGENT_PROGRAM:-}\"",
                        "E=\"${AOE_AGENT_EXE:-}\"",
                        "readlink /proc/$P/exe",
                        "command -v jq >/dev/null 2>&1 || exit 0",
                        "jq -r ",
                        ".session_id|type",
                        // Refuses option-shaped ids like the host's `is_valid_session_id`.
                        "case \"$SID\" in \"\"|-*|*[!0-9a-zA-Z._-]*) exit 0 ;; esac",
                        "[ \"${#SID}\" -le 256 ] || exit 0",
                        ".session_id.$$.tmp",
                    ],
                ]
                .concat(),
                vec!["grep -oE", "__extract-session-id"],
            ),
        ];
        for (label, cmd, present, absent) in cases {
            for token in present {
                assert!(cmd.contains(token), "{label}: missing {token:?}: {cmd}");
            }
            for token in absent {
                assert!(!cmd.contains(token), "{label}: unexpected {token:?}: {cmd}");
            }
        }

        let host = hook_command_session_id(
            HookInstallTarget::Host,
            HookIdentityField::ConversationIdOrSessionId,
            None,
        );
        assert!(host.contains("--field conversation-id-or-session-id"));
        let sandbox = hook_command_session_id(
            HookInstallTarget::Sandbox,
            HookIdentityField::ConversationIdOrSessionId,
            None,
        );
        for token in [".conversation_id", ".session_id", "elif"] {
            assert!(sandbox.contains(token), "{sandbox}");
        }
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn host_status_command_bakes_per_user_base() {
        for euid in [1000u32, 65534, 0] {
            let _g = crate::hooks::test_support::BaseGuard::with_base(PathBuf::from(format!(
                "/tmp/aoe-hooks-{euid}"
            )));
            let cmd = hook_command("running", HookInstallTarget::Host);
            assert!(cmd.contains(&format!("B=/tmp/aoe-hooks-{euid};")), "{cmd}");
            assert!(cmd.contains("ME=$(id -u 2>/dev/null)"), "{cmd}");
        }
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn host_status_command_writes_under_base_with_space() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let base = tmp.path().join("hook status");
        let _guard = crate::hooks::test_support::BaseGuard::with_base(base.clone());
        let script = hook_command("running", HookInstallTarget::Host);
        assert!(is_aoe_hook_command(&script));

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &script])
            .current_dir(tmp.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("AOE_INSTANCE_ID", "instance")
            .stdin(Stdio::null());
        let output = crate::process::run_with_timeout_process_group(
            &mut command,
            std::time::Duration::from_secs(10),
        )
        .unwrap()
        .expect("host status hook timed out");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            std::fs::read_to_string(base.join("instance/status")).unwrap(),
            "running"
        );
    }

    #[test]
    fn is_aoe_hook_command_distinguishes_ours_from_user_commands() {
        let ours = [
            hook_command("running", HookInstallTarget::Host),
            hook_command("idle", HookInstallTarget::Host),
            hook_command("waiting", HookInstallTarget::Sandbox),
            hook_command_session_id(HookInstallTarget::Host, HookIdentityField::SessionId, None),
            hook_command_session_id(
                HookInstallTarget::Sandbox,
                HookIdentityField::SessionId,
                Some("codex"),
            ),
            // Legacy forms without the trailing marker match via the path sentinel.
            "sh -c 'unset IFS; set -f; umask 077; \
             [ -n \"$AOE_INSTANCE_ID\" ] || exit 0; \
             D=\"/tmp/aoe-hooks/$AOE_INSTANCE_ID\"; mkdir -p \"$D\" 2>/dev/null; \
             exit 0'"
                .to_string(),
            "sh -c '[ -n \"$AOE_INSTANCE_ID\" ] || exit 0; \
             case \"$AOE_INSTANCE_ID\" in *[!0-9a-zA-Z_-]*) exit 0 ;; esac; \
             mkdir -p \"/tmp/aoe-hooks/$AOE_INSTANCE_ID\" 2>/dev/null; \
             printf running > \"/tmp/aoe-hooks/$AOE_INSTANCE_ID/status\" 2>/dev/null; \
             exit 0'"
                .to_string(),
        ];
        for cmd in &ours {
            assert!(is_aoe_hook_command(cmd), "must match: {cmd}");
        }
        for cmd in [
            "ls /tmp/aoe-hooks",
            "echo 'cleaning aoe-hooks dir'",
            "rm -rf /tmp/aoe-hooks-1000",
            "cat /var/log/aoe-hooks.log",
            "sh -c 'aoe-hooks stuff'",
            "aoe-hooks --foo",
            "echo aoe-hooks",
            "echo \" # aoe-hooks comment\"",
            "bash -c \"cd ~ && # aoe-hooks placeholder\nls\"",
            "# aoe-hooks: clean up tmp dir",
            "echo '# aoe-hooks'",
            "echo \"# aoe-hooks\"",
            "X='hidden # aoe-hooks'",
            "say 'task done: # aoe-hooks'",
        ] {
            assert!(!is_aoe_hook_command(cmd), "must not match: {cmd}");
        }
    }

    /// Hostile IFS, umask and a cwd full of glob bait must not stop the write
    /// or widen the instance dir.
    #[test]
    fn host_status_command_survives_hostile_environment() {
        let tmp = TempDir::new().unwrap();
        let base = tight_dir(&tmp.path().join("aoe-hooks"));
        let cwd = tmp.path().join("cwd");
        std::fs::create_dir(&cwd).unwrap();
        let decoys = ["glob-decoy-1", "drwxrwxrwx", "1000", "65534"];
        for name in decoys {
            std::fs::write(cwd.join(name), b"untouched").unwrap();
        }
        let cmd =
            hook_command_with_base("waiting", base.to_str().unwrap(), HookInstallTarget::Host);

        run_hook("sh", &format!("umask 022; {cmd}"), "hostile", "", |c| {
            c.env("IFS", "d").current_dir(&cwd);
        });

        let inst = base.join("hostile");
        assert_eq!(
            std::fs::read_to_string(inst.join("status")).unwrap(),
            "waiting"
        );
        let mode = std::fs::metadata(&inst).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "got {mode:o}");
        for name in decoys {
            assert_eq!(
                std::fs::read_to_string(cwd.join(name)).unwrap(),
                "untouched"
            );
        }
    }

    #[test]
    fn host_status_command_exits_zero_when_it_cannot_write() {
        let tmp = TempDir::new().unwrap();

        // #1390: a base that cannot be created must not block the agent.
        let file_base = tmp.path().join("blocked");
        std::fs::write(&file_base, "not a dir").unwrap();
        run_hook(
            "sh",
            &host_status_command(&file_base),
            "blocked",
            "",
            |_| {},
        );

        let wide = tmp.path().join("wide");
        std::fs::create_dir(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o755)).unwrap();
        if shell_available("dash") {
            run_hook("dash", &host_status_command(&wide), "wide", "", |_| {});
            assert!(!wide.join("wide").exists(), "0o755 parent must be refused");
        }
    }

    #[test]
    fn host_status_command_rejects_traversal() {
        let tmp = TempDir::new().unwrap();
        let level1 = tmp.path().join("level1");
        let base = level1.join("base");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join(".canary"), b"keep").unwrap();
        let cmd = host_status_command(&base);

        for poisoned in ["..", "../../escape", "/etc", "foo/bar", "; rm -rf /;", ""] {
            run_hook("sh", &cmd, poisoned, "", |_| {});
        }

        for (dir, only) in [
            (&base, ".canary"),
            (&level1, "base"),
            (&tmp.path().to_path_buf(), "level1"),
        ] {
            let entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(
                entries,
                [std::ffi::OsString::from(only)],
                "{}",
                dir.display()
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn privdrop_host_status_command_refuses_alien_uid() {
        use crate::hooks::test_support::{make_alien_owned, privdrop_test_enabled};
        if !privdrop_test_enabled() {
            return;
        }
        assert!(
            shell_available("dash"),
            "dedicated Linux privdrop job requires dash"
        );
        let tmp = TempDir::new().unwrap();
        let base = tight_dir(&tmp.path().join("aoe-hooks-alien"));
        make_alien_owned(&base);
        run_hook("dash", &host_status_command(&base), "alien", "", |_| {});
        assert!(!base.join("alien").exists());
    }

    /// `ls -l` appends `+` for an ACL; a tight one is accepted, a widening one
    /// changes the mode glyphs and is refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn host_status_command_acl_handling() {
        let euid = nix::unistd::geteuid().as_raw();
        let probe_uid = [65534u32, 65533, 1, 2]
            .into_iter()
            .find(|u| *u != euid)
            .unwrap();
        let setfacl = |path: &Path, spec: &str| match Command::new("setfacl")
            .args(["-m", spec])
            .arg(path)
            .output()
        {
            Ok(o) if o.status.success() => true,
            other => {
                eprintln!("skipping: setfacl failed: {other:?}");
                false
            }
        };
        let accepted = |mode: &str| {
            matches!(
                mode,
                "drwx------" | "drwx------." | "drwx------+" | "drwx------@"
            )
        };
        let ls_mode = |path: &Path| {
            let out = Command::new("ls")
                .arg("-ldn")
                .arg(path)
                .env("LC_ALL", "C")
                .output()
                .unwrap();
            String::from_utf8(out.stdout)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .to_string()
        };

        let tight = format!("u::rwx,g::---,o::---,u:{probe_uid}:---,m::---");
        let wide = format!("u::rwx,g::---,o::---,u:{probe_uid}:r-x,m::r-x");
        for (id, spec, on_base, writes) in [
            ("acl_tight", &tight, true, true),
            ("acl_wide", &wide, false, false),
        ] {
            let tmp = TempDir::new().unwrap();
            let base = tight_dir(&tmp.path().join("base"));
            let inst = tight_dir(&base.join(id));
            if (on_base && !setfacl(&base, spec)) || !setfacl(&inst, spec) {
                return;
            }
            assert!(accepted(&ls_mode(&base)), "precondition: base accepted");
            let inst_mode = ls_mode(&inst);
            assert!(
                inst_mode.ends_with('+') && accepted(&inst_mode) == writes,
                "precondition: {inst_mode}"
            );

            run_hook("sh", &host_status_command(&base), id, "", |_| {});
            assert_eq!(inst.join("status").exists(), writes, "{id}");
        }
    }

    #[test]
    fn waiting_tools_command_gates_on_tool_name() {
        let cases = [
            (
                r#"{"session_id":"6cbahc1c","hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","tool_input":{"questions":[]}}"#,
                "waiting",
            ),
            (
                r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"ls"}}"#,
                "running",
            ),
            // An escaped mention inside a string value has different bytes.
            (
                r#"{"hook_event_name":"PreToolUse","tool_name":"Edit","tool_input":{"new_string":"match on \"tool_name\":\"AskUserQuestion\" here"}}"#,
                "running",
            ),
            ("", "running"),
        ];
        for (payload, want) in cases {
            let tmp = TempDir::new().unwrap();
            let base = tight_dir(&tmp.path().join("aoe-hooks"));
            let cmd = status_command_with_base(
                "running",
                &["AskUserQuestion".to_string()],
                None,
                base.to_str().unwrap(),
                HookInstallTarget::Host,
            );
            run_hook("sh", &cmd, "tools", payload, |_| {});
            assert_eq!(
                std::fs::read_to_string(base.join("tools/status")).unwrap(),
                want,
                "{payload}"
            );
        }
    }

    /// #5398: a daemon worker carries the pane's `AOE_INSTANCE_ID` but its own `session_id`.
    #[test]
    fn bound_status_command_drops_foreign_session_events() {
        let own = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let foreign = "11111111-2222-3333-4444-555555555555";
        let event = |id: &str, tool: &str| {
            format!(
                r#"{{"session_id":"{id}","hook_event_name":"PreToolUse","tool_name":"{tool}"}}"#
            )
        };
        let tools = ["AskUserQuestion".to_string()];
        let overlong = "a".repeat(257);
        // (sidecar, payload, waiting tools, expected status after a prior "idle")
        let cases: [(Option<&str>, String, &[String], &str); 10] = [
            (Some(own), event(own, "Bash"), &[], "running"),
            (Some(own), event(foreign, "Bash"), &[], "idle"),
            (Some(own), event(foreign, "AskUserQuestion"), &tools, "idle"),
            (Some(own), event(own, "AskUserQuestion"), &tools, "waiting"),
            (Some(own), event(own, "Bash"), &tools, "running"),
            (None, event(foreign, "Bash"), &[], "running"),
            (Some("bad id!"), event(foreign, "Bash"), &[], "running"),
            (Some("-bad"), event(foreign, "Bash"), &[], "running"),
            (Some(&overlong), event(foreign, "Bash"), &[], "running"),
            // An escaped mention of the pane's id inside a string value is not the event's id.
            (
                Some(own),
                format!(r#"{{"session_id":"{foreign}","prompt":"\"session_id\":\"{own}\""}}"#),
                &[],
                "idle",
            ),
        ];
        for target in [HookInstallTarget::Host, HookInstallTarget::Sandbox] {
            for (sidecar, payload, waiting_tools, want) in &cases {
                let tmp = TempDir::new().unwrap();
                let base = tight_dir(&tmp.path().join("aoe-hooks"));
                let inst = tight_dir(&base.join("bound"));
                std::fs::write(inst.join("status"), "idle").unwrap();
                if let Some(id) = sidecar {
                    std::fs::write(inst.join("session_id"), id).unwrap();
                }
                let cmd = status_command_with_base(
                    "running",
                    waiting_tools,
                    Some("claude"),
                    base.to_str().unwrap(),
                    target,
                );
                run_hook("sh", &cmd, "bound", payload, |_| {});
                assert_eq!(
                    std::fs::read_to_string(inst.join("status")).unwrap(),
                    *want,
                    "{sidecar:?} {payload}"
                );
            }
        }
    }

    /// A launch with a source publishes `session_id.<AOE_SESSION_SOURCE>`, so the guard must read that leaf.
    #[test]
    fn bound_status_command_reads_the_source_qualified_sidecar() {
        let source = "6f1c2d3e-4a5b-4c6d-8e7f-0a1b2c3d4e5f";
        let own = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let foreign = "11111111-2222-3333-4444-555555555555";
        // (source env, sidecar leaf, event id, expected status after a prior "idle")
        let cases = [
            (
                Some(source),
                format!("session_id.{source}"),
                foreign,
                "idle",
            ),
            (Some(source), format!("session_id.{source}"), own, "running"),
            // The unqualified file belongs to no launch of this pane.
            (Some(source), "session_id".to_string(), foreign, "running"),
            (None, "session_id".to_string(), foreign, "idle"),
            (Some("../x"), "session_id".to_string(), foreign, "running"),
        ];
        let targets = [HookInstallTarget::Host, HookInstallTarget::Sandbox];
        for ((env, leaf, id, want), target) in cases
            .into_iter()
            .flat_map(|case| targets.map(|target| (case.clone(), target)))
        {
            let tmp = TempDir::new().unwrap();
            let base = tight_dir(&tmp.path().join("aoe-hooks"));
            let inst = tight_dir(&base.join("bound"));
            std::fs::write(inst.join("status"), "idle").unwrap();
            std::fs::write(inst.join(&leaf), own).unwrap();
            let cmd = status_command_with_base(
                "running",
                &[],
                Some("claude"),
                base.to_str().unwrap(),
                target,
            );
            let payload = format!(r#"{{"session_id":"{id}"}}"#);
            run_hook("sh", &cmd, "bound", &payload, |c| {
                if let Some(env) = env {
                    c.env(crate::hooks::SESSION_SOURCE_ENV, env);
                }
            });
            assert_eq!(
                std::fs::read_to_string(inst.join("status")).unwrap(),
                want,
                "{target:?} {env:?} {leaf} {id}"
            );
            let qualified = inst.join(format!("status.{source}"));
            if matches!(target, HookInstallTarget::Host)
                && env == Some(source)
                && leaf == format!("session_id.{source}")
                && id == own
            {
                assert_eq!(
                    std::fs::read_to_string(qualified).unwrap(),
                    format!("{own}|running")
                );
            } else {
                assert!(
                    !qualified.exists(),
                    "only the matching current host launch may publish readiness"
                );
            }
        }
    }

    #[test]
    fn sandbox_session_id_command_extracts_top_level_id() {
        if !jq_available() {
            return;
        }
        let uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let decoy = "11111111-2222-3333-4444-555555555555";
        let cases = [
            (format!(r#"{{"session_id":"{uuid}","cwd":"/x"}}"#), Some(uuid)),
            (format!("{{\n  \"session_id\":\"{uuid}\",\n  \"cwd\":\"/x\"\n}}"), Some(uuid)),
            (r#"{"session_id":"AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"}"#.to_string(), Some("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE")),
            (format!(r#"{{"session_id":"{uuid}","prompt":"\"session_id\":\"{decoy}\""}}"#), Some(uuid)),
            // #1760: a textually earlier nested id must not win.
            (
                format!(r#"{{"context":{{"session_id":"{decoy}"}},"session_id":"conversation_opaque.123"}}"#),
                Some("conversation_opaque.123"),
            ),
            (
                format!(
                    "{{\n  \"hook_event_name\": \"PreToolUse\",\n  \"tool_input\": {{\n    \"session_id\": \"{decoy}\"\n  }},\n  \"prompt\": \"please do \\\"session_id\\\":\\\"{decoy}\\\" thing\",\n  \"session_id\": \"{uuid}\"\n}}"
                ),
                Some(uuid),
            ),
            (r#"{"cwd":"/x","other":"value"}"#.to_string(), None),
        ];
        for (payload, want) in cases {
            let tmp = TempDir::new().unwrap();
            let cmd = hook_command_session_id_sandbox(
                tmp.path().to_str().unwrap(),
                HookIdentityField::SessionId,
                None,
            );
            run_hook("sh", &cmd, "sid", &payload, |_| {});
            let got = std::fs::read_to_string(tmp.path().join("sid/session_id")).ok();
            assert_eq!(got.as_deref(), want, "{payload}");
        }

        // Hermes: the same foreground rule as `aoe __extract-session-id`.
        let foreground = "20261001_231100_a1b2c3";
        for (sid, platform, want) in [
            (foreground, "cli", Some(foreground)),
            (foreground, "subagent", None),
            ("bg_231100_a1b2c3", "cli", None),
        ] {
            let tmp = TempDir::new().unwrap();
            let cmd = hook_command_session_id_sandbox(
                tmp.path().to_str().unwrap(),
                HookIdentityField::HermesForegroundSessionId,
                None,
            );
            let payload =
                format!(r#"{{"session_id":"{sid}","extra":{{"platform":"{platform}"}}}}"#);
            run_hook("sh", &cmd, "sid", &payload, |_| {});
            let got = std::fs::read_to_string(tmp.path().join("sid/session_id")).ok();
            assert_eq!(got.as_deref(), want, "{payload}");
        }

        // The leaf follows the launch's source as the host writer's does; a malformed one writes nothing.
        let source = "6f1c2d3e-4a5b-4c6d-8e7f-0a1b2c3d4e5f";
        let qualified = format!("session_id.{source}");
        for (env, want_leaf) in [
            (Some(source), Some(qualified.as_str())),
            (None, Some("session_id")),
            (Some("6F1C2D3E-4A5B-4C6D-8E7F-0A1B2C3D4E5F"), None),
            (Some("../x"), None),
            (Some(""), None),
        ] {
            let tmp = TempDir::new().unwrap();
            let cmd = hook_command_session_id_sandbox(
                tmp.path().to_str().unwrap(),
                HookIdentityField::SessionId,
                None,
            );
            let payload = format!(r#"{{"session_id":"{uuid}"}}"#);
            run_hook("sh", &cmd, "sid", &payload, |c| {
                if let Some(env) = env {
                    c.env(crate::hooks::SESSION_SOURCE_ENV, env);
                }
            });
            let mut leaves: Vec<String> = std::fs::read_dir(tmp.path().join("sid"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            leaves.sort();
            assert_eq!(
                leaves,
                Vec::from_iter(want_leaf.map(str::to_owned)),
                "{env:?}"
            );
            if let Some(leaf) = want_leaf {
                let got = std::fs::read_to_string(tmp.path().join("sid").join(leaf)).unwrap();
                assert_eq!(got, uuid, "{env:?}");
            }
        }
    }

    #[test]
    fn sandbox_session_id_command_skips_nested_agent() {
        if !jq_available() {
            return;
        }
        if !Path::new("/proc/self/cmdline").exists() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let link = |name: &str, to: &Path| {
            let path = tmp.path().join(name);
            std::os::unix::fs::symlink(to, &path).unwrap();
            path
        };
        let sh = Path::new("/bin/sh");
        let agent = link("aoe-fake-agent", sh);
        let fallback = link("aoe-fake-fallback", sh);
        let wrapper = link("aoe-fake-wrapper", sh);
        let cursor = link("cursor-agent", sh);
        let retired = link("agent", sh);
        // Claude's native install: `claude` links to a file named for its version.
        let version = tmp.path().join("2.1.347");
        std::fs::copy(std::fs::canonicalize(sh).unwrap(), &version).unwrap();
        let version = std::fs::canonicalize(&version).unwrap();
        let claude = link("claude", &version);
        let payload = r#"{"session_id":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"}"#;
        let own = r#"eval "$HOOK"; true"#;
        let nested = r#""$NESTED" -c 'eval "$HOOK"; true'; true"#;
        for (id, outer, bin, program, exe, publisher, inner, writes) in [
            (
                "pane_agent",
                &agent,
                "aoe-fake-agent",
                None,
                None,
                None,
                None,
                true,
            ),
            (
                "nested_agent",
                &agent,
                "aoe-fake-agent",
                None,
                None,
                None,
                Some(&agent),
                false,
            ),
            (
                "wrapped_agent",
                &wrapper,
                "aoe-fake-agent",
                None,
                None,
                None,
                Some(&agent),
                true,
            ),
            (
                "pane_fallback_program",
                &fallback,
                "aoe-fake-agent",
                Some("aoe-fake-fallback"),
                None,
                None,
                None,
                true,
            ),
            (
                "nested_fallback_program",
                &fallback,
                "aoe-fake-agent",
                Some("aoe-fake-fallback"),
                None,
                None,
                Some(&fallback),
                false,
            ),
            (
                "mixed_primary_then_fallback",
                &agent,
                "aoe-fake-agent",
                Some("aoe-fake-fallback"),
                None,
                None,
                Some(&fallback),
                false,
            ),
            (
                "mixed_fallback_then_primary",
                &fallback,
                "aoe-fake-agent",
                Some("aoe-fake-fallback"),
                None,
                None,
                Some(&agent),
                false,
            ),
            (
                "version_pane",
                &version,
                "claude",
                None,
                Some(&version),
                Some("claude"),
                None,
                true,
            ),
            (
                "version_nested",
                &version,
                "claude",
                None,
                Some(&version),
                Some("claude"),
                Some(&claude),
                false,
            ),
            (
                "version_twice",
                &version,
                "claude",
                None,
                Some(&version),
                Some("claude"),
                Some(&version),
                false,
            ),
            (
                "cursor_pane",
                &cursor,
                "cursor-agent",
                None,
                None,
                Some("cursor-agent"),
                None,
                true,
            ),
            (
                "retired_in_cursor",
                &cursor,
                "cursor-agent",
                None,
                None,
                Some("cursor-agent"),
                Some(&retired),
                false,
            ),
            (
                "retired_pane",
                &retired,
                "agent",
                None,
                None,
                Some("cursor-agent"),
                None,
                true,
            ),
            (
                "cursor_in_retired",
                &retired,
                "agent",
                None,
                None,
                Some("cursor-agent"),
                Some(&cursor),
                false,
            ),
        ] {
            let hook = hook_command_session_id_sandbox(
                tmp.path().to_str().unwrap(),
                HookIdentityField::SessionId,
                publisher,
            );
            let script = if inner.is_some() { nested } else { own };
            run_hook(outer, script, id, payload, |c| {
                c.env("HOOK", &hook)
                    .env("AOE_AGENT_BIN", bin)
                    .env_remove("AOE_AGENT_PROGRAM")
                    .env_remove("AOE_AGENT_EXE");
                if let Some(program) = program {
                    c.env("AOE_AGENT_PROGRAM", program);
                }
                if let Some(inner) = inner {
                    c.env("NESTED", inner);
                }
                if let Some(exe) = exe {
                    c.env("AOE_AGENT_EXE", exe);
                }
            });
            assert_eq!(
                tmp.path().join(id).join("session_id").exists(),
                writes,
                "{id}"
            );
        }
    }

    /// Claude's Bash tool running `codex exec` (or Codex running `claude -p`) fires the nested
    /// agent's identity hook with the pane's inherited `AOE_*` environment. A publisher that names
    /// its agent must only write from that agent's pane, including one an earlier release launched
    /// under a retired name.
    #[test]
    fn sandbox_session_id_command_skips_a_different_agents_publisher() {
        if !jq_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let payload = r#"{"session_id":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"}"#;
        for (id, publisher, pane_agent, writes) in [
            ("same_agent", Some("codex"), Some("codex"), true),
            ("nested_other_agent", Some("codex"), Some("claude"), false),
            (
                "retired_name_pane",
                Some("cursor-agent"),
                Some("agent"),
                true,
            ),
            ("grok_agent_pane", Some("grok"), Some("agent"), false),
            ("pane_without_agent_bin", Some("codex"), None, true),
            ("unnamed_publisher", None, Some("claude"), true),
        ] {
            let cmd = hook_command_session_id_sandbox(
                tmp.path().to_str().unwrap(),
                HookIdentityField::SessionId,
                publisher,
            );
            run_hook("sh", &cmd, id, payload, |c| {
                c.env_remove("AOE_AGENT_BIN");
                if let Some(agent) = pane_agent {
                    c.env("AOE_AGENT_BIN", agent);
                }
            });
            assert_eq!(
                tmp.path().join(id).join("session_id").exists(),
                writes,
                "{id}"
            );
        }
    }

    /// #7067: Grok runs the installed Claude and Cursor hooks after its own for the same event, so
    /// each agent's hooks may only write in that agent's pane.
    #[test]
    #[serial_test::serial(hook_base)]
    fn installed_status_hooks_write_only_in_their_own_agents_pane() {
        use crate::hooks::test_support::{agent_events, read_json, BaseGuard};

        fn commands(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, value) in map {
                        match value.as_str().filter(|_| key == "command") {
                            Some(command) => out.push(command.to_string()),
                            None => commands(value, out),
                        }
                    }
                }
                serde_json::Value::Array(items) => {
                    items.iter().for_each(|item| commands(item, out));
                }
                _ => {}
            }
        }

        let (_guard, base, tmp) = BaseGuard::ready();
        let status = base.join("pane/status");
        for tool in ["claude", "cursor", "codex", "gemini", "qwen"] {
            let agent = crate::agents::get_agent(tool).unwrap();
            let path = tmp.path().join(format!("{tool}.json"));
            let events = agent_events(tool, &[]);
            let target = HookInstallTarget::Host;
            let format = agent.hook_config.as_ref().map(|config| config.format);
            if agent.sidecar_hooks.is_some() {
                crate::hooks::install_cursor_hooks_with_events(&path, target, &events).unwrap();
            } else if format == Some(crate::agents::HookFormat::CodexJson) {
                assert!(crate::hooks::install_codex_json_hooks(&path, &events, target).unwrap());
            } else {
                crate::hooks::install_hooks(&path, &events, target).unwrap();
            }
            let mut installed = Vec::new();
            commands(&read_json(&path), &mut installed);
            installed.retain(|command| command.contains("$D/status"));
            assert!(!installed.is_empty(), "{tool}");
            for command in installed {
                // Codex must re-approve a changed hook, so its text carries no guard.
                assert_eq!(command.contains("AOE_AGENT_BIN"), tool != "codex", "{tool}");
                for (pane_agent, writes) in [
                    (Some(agent.binary), true),
                    // A pane launched before `AOE_AGENT_BIN`.
                    (None, true),
                    (Some("grok"), tool == "codex"),
                ] {
                    tight_dir(status.parent().unwrap());
                    std::fs::write(&status, "error").unwrap();
                    run_hook("sh", &command, "pane", "{}", |c| {
                        if let Some(agent) = pane_agent {
                            c.env("AOE_AGENT_BIN", agent);
                        }
                    });
                    assert_eq!(
                        std::fs::read_to_string(&status).unwrap() != "error",
                        writes,
                        "{tool} hook in a {pane_agent:?} pane: {command}"
                    );
                }
            }
        }
    }

    /// A named-groups agent reads hook stdout as JSON, also from a command that exits early.
    #[test]
    #[serial_test::serial(hook_base)]
    fn named_group_commands_print_an_empty_json_object() {
        use crate::hooks::test_support::{named_group_events, read_json, BaseGuard};
        let (_guard, base, tmp) = BaseGuard::ready();
        let path = tmp.path().join("hooks.json");
        crate::hooks::install_named_group_hooks(
            &path,
            named_group_events(),
            HookInstallTarget::Host,
        )
        .unwrap();
        let group = &read_json(&path)["aoe"];
        let commands = [
            &group["PreInvocation"][0]["command"],
            &group["PreInvocation"][1]["command"],
            &group["PreToolUse"][0]["hooks"][0]["command"],
        ];
        let input = r#"{"conversationId":"c1","rootConversationId":"c1"}"#;
        // No instance id is the first early exit; the identity command also exits without AOE_HOOK_BIN.
        for id in ["pane", ""] {
            for command in commands {
                let command = command.as_str().unwrap();
                let output = run_hook("sh", command, id, input, |command| {
                    command.env_remove("AOE_HOOK_BIN");
                });
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    "{}",
                    "{id:?}: {command}"
                );
            }
        }
        assert_eq!(
            std::fs::read_to_string(base.join("pane/status")).unwrap(),
            "running"
        );
    }

    /// The container exports `AOE_AGENT_BIN` too, and an install from a release without the guard
    /// names no publisher.
    #[test]
    fn sandbox_status_command_writes_only_in_its_publishers_pane() {
        let tmp = TempDir::new().unwrap();
        let base = tight_dir(&tmp.path().join("aoe-hooks"));
        let path = "/opt/my-agent";
        let accented = "/home/jo\u{e3}o/bin/my-agent";
        for (id, publisher, pane_agent, writes) in [
            ("own", Some("claude"), Some("claude"), true),
            ("other", Some("claude"), Some("grok"), false),
            ("pane_without_agent_bin", Some("claude"), None, true),
            ("unnamed_publisher", None, Some("claude"), true),
            // A Cursor pane an earlier release launched as `agent`, and Grok's `agent` never.
            ("retired_name", Some("cursor-agent"), Some("agent"), true),
            ("not_its_retired_name", Some("grok"), Some("agent"), false),
            // A status-only plugin may launch a path, which the pane then names in full.
            ("own_path", Some(path), Some(path), true),
            ("path_in_another_pane", Some(path), Some("claude"), false),
            ("path_is_not_its_name", Some(path), Some("my-agent"), false),
            ("accented_own", Some(accented), Some(accented), true),
            ("accented_other", Some(accented), Some("claude"), false),
            ("not_quotable", Some("/opt/$(id)"), Some("claude"), true),
        ] {
            let command = status_command_with_base(
                "idle",
                &[],
                publisher,
                base.to_str().unwrap(),
                HookInstallTarget::Sandbox,
            );
            run_hook("sh", &command, id, "{}", |c| {
                if let Some(agent) = pane_agent {
                    c.env("AOE_AGENT_BIN", agent);
                }
            });
            assert_eq!(base.join(id).join("status").exists(), writes, "{id}");
        }
    }

    #[test]
    fn disclosed_publisher_matches_the_installed_command() {
        for publisher in ["a b", "x'y", "$(id)", "", "/opt/my-agent"] {
            assert_eq!(identity_publisher_arg(Some(publisher)), "", "{publisher:?}");
        }
        assert_eq!(
            identity_publisher_arg(Some("my-agent.1")),
            " --agent my-agent.1"
        );
        assert_eq!(identity_publisher_arg(None), "");
    }

    #[test]
    fn identity_commands_name_their_publisher() {
        let host = hook_command_session_id(
            HookInstallTarget::Host,
            HookIdentityField::SessionId,
            Some("codex"),
        );
        assert!(
            host.contains("__extract-session-id --field session-id --agent codex"),
            "{host}"
        );
        let sandbox = hook_command_session_id(
            HookInstallTarget::Sandbox,
            HookIdentityField::SessionId,
            Some("codex"),
        );
        assert!(
            sandbox.contains("[ \"$AOE_AGENT_BIN\" = codex ] || exit 0"),
            "{sandbox}"
        );
        // A name that would need quoting inside the `sh -c` body is dropped, not interpolated.
        let unsafe_name = hook_command_session_id(
            HookInstallTarget::Host,
            HookIdentityField::SessionId,
            Some("co'dex"),
        );
        assert!(!unsafe_name.contains("--agent"), "{unsafe_name}");
        for agent in crate::agents::native_agents() {
            let command = hook_command_session_id(
                HookInstallTarget::Host,
                HookIdentityField::SessionId,
                Some(agent.binary),
            );
            assert!(
                command.contains(&format!("--agent {}", agent.binary)),
                "{} binary must be bakeable: {command}",
                agent.name
            );
        }
    }
}
