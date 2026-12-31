//! tmux session environment helpers; `-h` variables are not inherited by children.

use anyhow::bail;
use std::collections::{HashMap, HashSet};

pub const SERVE_TOKEN_ENV: &str = "AOE_SERVE_TOKEN";

/// Credentials no agent may inherit. The last two are for Clients only.
pub const SECRET_ENV: [&str; 5] = [
    SERVE_TOKEN_ENV,
    "AOE_SERVE_PASSPHRASE",
    "AOE_CITYHALL_BUNDLE_TOKEN",
    "AOE_DAEMON_TOKEN",
    "AOE_DAEMON_PASSPHRASE",
];

pub const AOE_INSTANCE_ID_KEY: &str = "AOE_INSTANCE_ID";
pub const AOE_CAPTURED_SESSION_ID_KEY: &str = "AOE_CAPTURED_SESSION_ID";
pub const AOE_OMP_CAPTURE_META_KEY: &str = "AOE_OMP_CAPTURE_META";
pub const AOE_OMP_LAUNCH_ID_KEY: &str = "AOE_OMP_LAUNCH_ID";
pub const AOE_OMP_CAPTURE_READY_KEY: &str = "AOE_OMP_CAPTURE_READY";
pub const AOE_TERMINAL_HANDOFF_ID_KEY: &str = "AOE_TERMINAL_HANDOFF_ID";
pub const AOE_TERMINAL_HANDOFF_GENERATION_KEY: &str = "AOE_TERMINAL_HANDOFF_GENERATION";

pub fn set_hidden_env(session_name: &str, key: &str, value: &str) -> anyhow::Result<()> {
    let output = crate::tmux::tmux_command()
        .args(["set-environment", "-h", "-t", session_name, key, value])
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "tmux set-environment -h -t '{}' {}: exit {}: {}",
            session_name,
            key,
            output.status,
            stderr.trim()
        );
    }
    Ok(())
}

pub fn get_hidden_env(session_name: &str, key: &str) -> Option<String> {
    fetch_env(session_name, key, true)
}

pub(crate) fn get_env(session_name: &str, key: &str) -> Option<String> {
    fetch_env(session_name, key, false)
}

fn fetch_env(session_name: &str, key: &str, hidden: bool) -> Option<String> {
    let mut command = crate::tmux::tmux_command();
    command.arg("show-environment");
    if hidden {
        command.arg("-h");
    }
    let output = command.args(["-t", session_name, key]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.trim();
    // `-KEY` means the variable is marked for removal.
    if line.starts_with('-') {
        return None;
    }
    line.split_once('=').map(|(_, value)| value.to_string())
}

pub fn remove_hidden_env(session_name: &str, key: &str) -> anyhow::Result<()> {
    let output = crate::tmux::tmux_command()
        .args(["set-environment", "-h", "-u", "-t", session_name, key])
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Failed to remove hidden env var: {}", stderr);
    }
    Ok(())
}

/// Remove `keys` from the environment a running server gives to new panes.
/// Without tmux or a server there is nothing to remove.
pub fn unset_global_env(keys: &[&str]) -> anyhow::Result<()> {
    let args = chain_segments(keys, |_, key| strings(["set-environment", "-g", "-u", key]));
    match crate::tmux::run_tmux_command_with_timeout(crate::tmux::tmux_query_command().args(args)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(out) if out.status.success() || crate::tmux::tmux_no_server_running(&out.stderr) => {
            Ok(())
        }
        Ok(out) => bail!("{}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

/// Join per-entry argv segments with `;` into one tmux invocation.
fn chain_segments<T>(entries: &[T], segment: impl Fn(usize, &T) -> Vec<String>) -> Vec<String> {
    let mut args = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            args.push(";".to_string());
        }
        args.extend(segment(i, entry));
    }
    args
}

/// Run a chained write; on failure fall back to `sequential` per entry, logging
/// (not propagating) each failure.
fn run_write_batch<T>(
    entries: &[T],
    what: &str,
    segment: impl Fn(usize, &T) -> Vec<String>,
    sequential: impl Fn(&T) -> anyhow::Result<()>,
) {
    if entries.is_empty() {
        return;
    }
    let failure = match crate::tmux::tmux_command()
        .args(chain_segments(entries, segment))
        .output()
    {
        Ok(out) if out.status.success() => return,
        Ok(out) => format!("failed (exit {})", out.status),
        Err(e) => format!("error: {e}"),
    };
    tracing::debug!(target: "tmux.command",
        "Batch tmux {what} {failure}, falling back to sequential calls"
    );
    for entry in entries {
        if let Err(e) = sequential(entry) {
            tracing::debug!(target: "tmux.command", "Sequential tmux {what} failed: {e}");
        }
    }
}

/// Best-effort: failures are logged, never returned.
pub fn remove_hidden_env_batch(entries: &[(&str, &str)]) -> anyhow::Result<()> {
    run_write_batch(
        entries,
        "set-environment -u",
        |_, (session, key)| strings(["set-environment", "-h", "-u", "-t", session, key]),
        |(session, key)| remove_hidden_env(session, key),
    );
    Ok(())
}

/// Best-effort: failures are logged, never returned.
pub fn set_hidden_env_batch(entries: &[(&str, &str, &str)]) -> anyhow::Result<()> {
    run_write_batch(
        entries,
        "set-environment",
        |_, (session, key, value)| strings(["set-environment", "-h", "-t", session, key, value]),
        |(session, key, value)| set_hidden_env(session, key, value),
    );
    Ok(())
}

fn strings<const N: usize>(parts: [&str; N]) -> Vec<String> {
    parts.map(str::to_string).to_vec()
}

/// Marker line prefix ahead of each batched segment. It carries the batch index,
/// not the session name: tmux rewrites non-ASCII bytes to `_` for a non-UTF-8
/// client, and digits survive that rewrite injectively.
const BATCH_MARKER: char = '@';

/// Read `key` from many sessions in one tmux call, in input order. tmux aborts a
/// `;` chain at the first failing command, so each segment reads the whole hidden
/// environment (which cannot fail on an unset key); sessions whose marker never
/// came back are re-read sequentially.
pub fn get_hidden_env_batch(session_names: &[&str], key: &str) -> Vec<(String, Option<String>)> {
    if session_names.is_empty() {
        return Vec::new();
    }
    let output = crate::tmux::tmux_command()
        .args(batch_args(session_names))
        .output();
    let mut covered = match output {
        Ok(out) => parse_batch_output(&String::from_utf8_lossy(&out.stdout), session_names, key),
        Err(e) => {
            tracing::debug!(target: "tmux.command",
                "Batch tmux show-environment error: {}, falling back to sequential reads",
                e
            );
            HashMap::new()
        }
    };
    let mut repaired = 0usize;
    let results: Vec<(String, Option<String>)> = session_names
        .iter()
        .map(|name| {
            let value = covered.remove(name).unwrap_or_else(|| {
                repaired += 1;
                get_hidden_env(name, key)
            });
            (name.to_string(), value)
        })
        .collect();
    if repaired > 0 {
        tracing::debug!(target: "tmux.command",
            "Batch tmux show-environment covered {} of {} sessions; read the rest sequentially",
            session_names.len() - repaired,
            session_names.len()
        );
    }
    results
}

fn batch_args(session_names: &[&str]) -> Vec<String> {
    chain_segments(session_names, |i, session| {
        let mut args = strings(["display-message", "-p", "-t", session]);
        args.push(format!("{BATCH_MARKER}{i}"));
        args.extend(strings([
            ";",
            "show-environment",
            "-h",
            "-s",
            "-t",
            session,
        ]));
        args
    })
}

/// `key`'s value per session whose marker came back (`None` = unset). A session
/// that is absent was never reached or its block did not parse; the caller
/// must re-read it.
fn parse_batch_output<'a>(
    output: &str,
    session_names: &[&'a str],
    key: &str,
) -> HashMap<&'a str, Option<String>> {
    let mut values: HashMap<&str, Option<String>> = HashMap::new();
    let mut unparsed: HashSet<&str> = HashSet::new();
    let mut read_key: HashSet<&str> = HashSet::new();
    let mut current: Option<&str> = None;
    let mut rest = output;
    while !rest.is_empty() {
        let (line, after_line) = split_line(rest);
        let marked = line.trim().strip_prefix(BATCH_MARKER);
        if let Some(name) = marked
            .and_then(|i| i.parse::<usize>().ok())
            .and_then(|i| session_names.get(i).copied())
        {
            // tmux prints each marker once, and each key once per session.
            if values.insert(name, None).is_some() {
                unparsed.insert(name);
            }
            current = Some(name);
            rest = after_line;
            continue;
        }
        if let Some((name, value, after_entry)) = parse_env_entry(rest) {
            if name == key {
                if let Some(session) = current {
                    if !read_key.insert(session) {
                        unparsed.insert(session);
                    }
                    values.insert(session, value);
                }
            }
            rest = after_entry;
            continue;
        }
        // An unknown marker ends the block; any other stray line spoils it.
        if marked.is_some() {
            current = None;
        } else if let Some(session) = current {
            unparsed.insert(session);
        }
        rest = after_line;
    }
    for name in unparsed {
        values.remove(name);
    }
    values
}

/// Consume one `show-environment -s` record: `(name, value, remainder)`. `-s`
/// quotes and escapes values, so scanning to the unescaped quote stops a
/// multi-line value from forging a `KEY=` line; the `; export <name>;` tail is
/// required.
fn parse_env_entry(input: &str) -> Option<(&str, Option<String>, &str)> {
    if let Some(rest) = input.strip_prefix("unset ") {
        let (line, after) = split_line(rest);
        let name = line.strip_suffix(';')?;
        return (!name.is_empty()).then_some((name, None, after));
    }
    let (head, _) = split_line(input);
    let name = &input[..head.find("=\"")?];
    if name.is_empty() {
        return None;
    }
    let mut value = String::new();
    let body = &input[name.len() + 2..];
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => value.push(chars.next()?.1),
            '"' => {
                let (tail, after) = split_line(&body[i + 1..]);
                let exported = tail.strip_prefix("; export ")?.strip_suffix(';')?;
                return (exported == name).then_some((name, Some(value), after));
            }
            _ => value.push(c),
        }
    }
    None
}

fn split_line(input: &str) -> (&str, &str) {
    match input.split_once('\n') {
        Some((line, rest)) => (line.strip_suffix('\r').unwrap_or(line), rest),
        None => (input, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, value: &str) -> String {
        format!("{name}=\"{value}\"; export {name};\n")
    }

    fn marked(index: usize, body: &str) -> String {
        format!("{BATCH_MARKER}{index}\n{body}")
    }

    #[test]
    fn a_tmux_command_hands_no_secret_to_a_server_it_starts() {
        let command = crate::tmux::tmux_command();
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name)
            .collect();
        for name in SECRET_ENV {
            assert!(removed.contains(&name.as_ref()), "{name}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_does_not_keep_a_descriptor_that_was_open_when_it_started() {
        use nix::fcntl::{fcntl, FcntlArg};
        use std::os::fd::{FromRawFd, OwnedFd};

        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        // Inheritable, as every pipe is for a moment on macOS.
        let null = std::fs::File::open("/dev/null").unwrap();
        let fd = fcntl(&null, FcntlArg::F_DUPFD(200)).unwrap();
        // SAFETY: `fd` is new and owned here only.
        let _open = unsafe { OwnedFd::from_raw_fd(fd) };
        let temp = tempfile::tempdir().unwrap();
        // A socket of its own, so that this command starts the server.
        let tmux = |args: &[&str]| {
            let mut command = crate::tmux::tmux_command();
            command.arg("-S").arg(temp.path().join("own"));
            let output = command.args(["-f", "/dev/null"]).args(args).output();
            let output = output.unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let pid = tmux(&["new-session", "-d", "-P", "-F", "#{pid}", "sleep 60"]);
        let open = std::path::Path::new("/proc").join(pid.trim()).join("fd");
        let (stdin, kept) = (open.join("0").exists(), open.join(fd.to_string()).exists());
        tmux(&["kill-server"]);
        assert!(stdin, "the server's descriptors can be read");
        assert!(!kept);
    }

    #[test]
    fn unset_global_env_removes_every_name_from_a_running_server() {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let keys = [
            "AOE_TEST_GLOBAL_A_7403",
            "AOE_TEST_GLOBAL_UNSET_7403",
            "AOE_TEST_GLOBAL_B_7403",
        ];
        let server = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_unset_global");
        let tmux = |args: &[&str]| {
            let output = crate::tmux::tmux_command().args(args).output().unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        tmux(&["new-session", "-d", "-s", server.name(), "sleep 60"]);
        for key in [keys[0], keys[2]] {
            tmux(&["set-environment", "-g", key, "made-up"]);
        }
        unset_global_env(&keys).unwrap();
        let left = tmux(&["show-environment", "-g"]);
        assert!(!left.contains("AOE_TEST_GLOBAL_"), "{left}");
        assert!(unset_global_env(&["no=name"]).is_err(), "a refusal is told");
        let _path = crate::session::test_support::EnvGuard::set(&[("PATH", "/nonexistent")]);
        unset_global_env(&keys).expect("no tmux holds nothing");
    }

    #[test]
    fn test_parse_batch_output() {
        let m = BATCH_MARKER;
        let key = "AOE_INSTANCE_ID";
        let id = entry(key, "abc123");
        let cases = vec![
            (marked(0, &id), &["s1"][..], vec![Some(Some("abc123"))]),
            (marked(0, ""), &["s1"][..], vec![Some(None)]),
            (
                marked(0, &entry(AOE_CAPTURED_SESSION_ID_KEY, "other")),
                &["s1"][..],
                vec![Some(None)],
            ),
            (
                marked(0, "unset AOE_INSTANCE_ID;\n"),
                &["s1"][..],
                vec![Some(None)],
            ),
            (
                marked(0, &entry(key, "value=with=equals")),
                &["s1"][..],
                vec![Some(Some("value=with=equals"))],
            ),
            (
                marked(0, &entry(key, r#"a\"b\\c"#)),
                &["s1"][..],
                vec![Some(Some(r#"a"b\c"#))],
            ),
            (
                format!("{m}0\n{id}{m}1\n{m}2\n{}", entry(key, "xyz789")),
                &["s1", "s2", "s3"][..],
                vec![Some(Some("abc123")), Some(None), Some(Some("xyz789"))],
            ),
            (
                format!("{m}0\n{id}"),
                &["s1", "s2"][..],
                vec![Some(Some("abc123")), None],
            ),
            (String::new(), &["s1", "s2"][..], vec![None, None]),
            (id.clone(), &["s1"][..], vec![None]),
            (
                format!("{m}9\n{}{m}0\n{id}", entry(key, "nope")),
                &["s1"][..],
                vec![Some(Some("abc123"))],
            ),
            (
                format!("  {m}0  \n{id}"),
                &["s1"][..],
                vec![Some(Some("abc123"))],
            ),
            (format!("{m}0\nnot an entry\n{id}"), &["s1"][..], vec![None]),
            (
                format!("{m}0\n{id}{m}0\n{}", entry(key, "second")),
                &["s1"][..],
                vec![None],
            ),
            (
                format!("{m}0\n{id}{}", entry(key, "second")),
                &["s1"][..],
                vec![None],
            ),
            (
                format!("{m}0\nAOE_INSTANCE_ID=\"real\"; export AOE_INSTANCE_ID; junk\n"),
                &["s1"][..],
                vec![None],
            ),
            (
                format!("{m}0\n{}", entry(key, "cafe-id")),
                &["aoe_caf\u{e9}", "aoe_caf_"][..],
                vec![Some(Some("cafe-id")), None],
            ),
            (
                format!(
                    "{m}0\n{}{}",
                    entry(key, "real-id"),
                    entry("ZZZ", "unrelated\nAOE_INSTANCE_ID=spoofed-id"),
                ),
                &["s1"][..],
                vec![Some(Some("real-id"))],
            ),
            (
                format!("{m}0\n{}", entry("AAA", "x\nAOE_INSTANCE_ID=spoofed-id")),
                &["s1"][..],
                vec![Some(None)],
            ),
            (
                format!(
                    "{m}0\n{}{m}1\n{}",
                    entry("ZZZ", &format!("x\n{m}1\nAOE_INSTANCE_ID=spoofed-id")),
                    entry(key, "s2-id"),
                ),
                &["s1", "s2"][..],
                vec![Some(None), Some(Some("s2-id"))],
            ),
            (
                format!(
                    "{m}0\n{}",
                    entry(
                        "NASTY",
                        "a\\\"; export ZZZ;\nAOE_INSTANCE_ID=\\\"spoofed-id\\\""
                    ),
                ),
                &["s1"][..],
                vec![Some(None)],
            ),
        ];
        for (output, sessions, expected) in cases {
            let parsed = parse_batch_output(&output, sessions, key);
            let got: Vec<Option<Option<&str>>> = sessions
                .iter()
                .map(|name| parsed.get(name).map(|v| v.as_deref()))
                .collect();
            assert_eq!(got, expected, "values for {output:?}");
        }
    }
}
