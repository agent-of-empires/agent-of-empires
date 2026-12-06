//! Session ID capture for every supported agent, plus the shared exclusion and validation rules.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

pub(crate) use crate::session::path_identity::canonicalize_or_raw;
use anyhow::{Context, Result};
use uuid::Uuid;

mod claude;
mod codex;
mod container_env;
mod gemini;
mod hermes;
mod kimi;
mod omp;
mod opencode;
mod pi;
mod prime;

pub(crate) use claude::encode_claude_project_path;
pub(crate) use claude::exports_claude_store;
pub(crate) use claude::{
    claude_home_for_host_environment, claude_host_transcript_confirmed_absent,
    claude_host_transcript_lookup, claude_transcript_confirmed_absent_in,
    claude_transcript_lookup_in, is_default_claude_store, is_explicit_claude_store_route,
    ClaudeStorePin,
};
#[cfg(test)]
pub(crate) use codex::with_codex_admission_scan_limit;
pub(crate) use codex::{
    codex_poll_fn_sandboxed_store, codex_rollout_records_container_cwd, codex_rollout_records_cwd,
    CodexRolloutScanLimit,
};
pub(crate) use container_env::{container_exec_command, read_container_environment};
pub(crate) use gemini::{
    gemini_poll_fn_sandboxed_store, parse_gemini_session_json, project_hash,
    GEMINI_SCAN_MAX_CANDIDATES, GEMINI_SESSION_MAX_BYTES,
};
pub(crate) use hermes::hermes_poll_fn_sandboxed_store;
pub(crate) use kimi::{kimi_poll_fn_sandboxed_store, selected_index_record, KIMI_INDEX_MAX_BYTES};
pub(crate) use omp::*;
pub(crate) use opencode::{fork_opencode_session_id, preassign_opencode_session_id};
pub(crate) use pi::{
    extract_pi_header_fields, find_pi_transcript, pi_sidecar_poll_fn, read_pi_session_observation,
};
pub(crate) use prime::{
    hand_off_root_transcript as hand_off_prime_root_transcript, prime_agent_poll_fn_sandboxed,
    root_session_header, validate_root_transcript as validate_prime_root_transcript,
    PrimeRootPublication, PRIME_AGENT_HEADER_SCAN_BYTES, PRIME_AGENT_MAX_SESSION_FILES,
};

pub(crate) fn canonicalize_allowing_missing_leaf(path: &Path) -> Option<PathBuf> {
    let mut resolved = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        if let Ok(canonical) = resolved.canonicalize() {
            let mut identity = canonical;
            for component in missing.iter().rev() {
                identity.push(component);
            }
            return Some(identity);
        }
        let name = resolved.file_name()?.to_os_string();
        missing.push(name);
        resolved = resolved.parent()?.to_path_buf();
    }
}

/// The capture boundary check that keeps invalid ids out of storage.
pub(crate) fn validated_session_id(id: String) -> Option<String> {
    if is_valid_session_id(&id) {
        Some(id)
    } else {
        tracing::warn!(target: "session.capture", "Captured session ID failed validation: {:?}", id);
        None
    }
}

/// A UUID v4 for pinning an agent session id at launch.
pub(crate) fn generate_session_uuid() -> String {
    Uuid::new_v4().to_string()
}

pub(crate) const MAX_SESSION_ID_LEN: usize = 256;

pub(crate) fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.len() <= MAX_SESSION_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

pub(crate) fn compose_exclusion(
    current_instance_id: &str,
    extra: &HashSet<crate::session::ConversationBinding>,
    source: Option<&crate::session::ExecutionBinding>,
) -> HashSet<String> {
    compose_exclusion_in(
        current_instance_id,
        extra,
        &crate::tmux::LiveSessionSnapshot::new(),
        source,
    )
}

fn compose_exclusion_in(
    current_instance_id: &str,
    extra: &HashSet<crate::session::ConversationBinding>,
    live: &crate::tmux::LiveSessionSnapshot,
    source: Option<&crate::session::ExecutionBinding>,
) -> HashSet<String> {
    let mut set = build_exclusion_set(current_instance_id, live, source);
    set.extend(
        extra
            .iter()
            .filter(|binding| binding.excludes_capture(&binding.session_id, source))
            .map(|binding| binding.session_id.clone()),
    );
    set
}

/// compose_exclusion plus every conversation id parked by a same-project
/// peer's engine swap; the peer still owns those whatever its current tool.
pub(crate) fn compose_exclusion_with_persisted_peers(
    current_instance_id: &str,
    current_project_path: &str,
    instances: &[crate::session::Instance],
    retroactive_capture_excludes: &HashSet<crate::session::ConversationBinding>,
    source: Option<&crate::session::ExecutionBinding>,
) -> HashSet<String> {
    let live = crate::tmux::LiveSessionSnapshot::new();
    let mut set = compose_exclusion_in(
        current_instance_id,
        retroactive_capture_excludes,
        &live,
        source,
    );
    let canonical_current = canonicalize_or_raw(current_project_path);
    for inst in instances {
        if inst.id == current_instance_id
            || canonicalize_or_raw(&inst.project_path) != canonical_current
        {
            continue;
        }
        for parked in inst.prior_tool_session_ids.values() {
            if let Some(sid) = parked
                .agent_session_id
                .as_deref()
                .filter(|sid| !sid.is_empty())
            {
                if owner_excludes(source, parked.agent_session_binding.as_ref(), sid) {
                    set.insert(sid.to_string());
                }
            }
        }
    }
    set
}

fn build_exclusion_set(
    current_instance_id: &str,
    live: &crate::tmux::LiveSessionSnapshot,
    source: Option<&crate::session::ExecutionBinding>,
) -> HashSet<String> {
    let Some(names) = live.names() else {
        return HashSet::new();
    };
    let aoe_sessions: Vec<&str> = names
        .filter(|name| {
            name.starts_with(crate::tmux::SESSION_PREFIX)
                && !name.starts_with(crate::tmux::TOOL_PREFIX)
        })
        .collect();
    if aoe_sessions.is_empty() {
        return HashSet::new();
    }
    let instance_ids = crate::tmux::env::get_hidden_env_batch(
        &aoe_sessions,
        crate::tmux::env::AOE_INSTANCE_ID_KEY,
    )
    .into_iter()
    .collect::<std::collections::HashMap<_, _>>();
    let other_sessions: Vec<&str> = instance_ids
        .iter()
        .filter(|(_, owner)| {
            owner
                .as_deref()
                .is_some_and(|owner| owner != current_instance_id)
        })
        .map(|(name, _)| name.as_str())
        .collect();
    if other_sessions.is_empty() {
        return HashSet::new();
    }
    let captured_ids = crate::tmux::env::get_hidden_env_batch(
        &other_sessions,
        crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY,
    );
    let mut owners = std::collections::HashMap::new();
    if source.is_some() && captured_ids.iter().any(|(_, sid)| sid.is_some()) {
        let owner_ids = instance_ids
            .values()
            .filter_map(Option::as_deref)
            .collect::<HashSet<_>>();
        let loaded = (|| -> Result<()> {
            for profile in crate::session::list_profiles()? {
                for instance in crate::session::Storage::open_unwatched(&profile)?.load()? {
                    if !owner_ids.contains(instance.id.as_str()) {
                        continue;
                    }
                    match owners.entry(instance.id) {
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(instance.agent_session_binding.filter(|binding| {
                                instance.agent_session_id.as_deref()
                                    == Some(binding.session_id.as_str())
                            }));
                        }
                        std::collections::hash_map::Entry::Occupied(mut entry) => {
                            entry.insert(None);
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = loaded {
            tracing::debug!(target: "session.capture", %error, "capture owner scan failed");
            owners.clear();
        }
    }
    captured_ids
        .into_iter()
        .filter_map(|(name, sid)| {
            let sid = sid?;
            let owner = instance_ids
                .get(&name)
                .and_then(Option::as_ref)
                .and_then(|id| owners.get(id))
                .and_then(Option::as_ref);
            owner_excludes(source, owner, &sid).then_some(sid)
        })
        .collect()
}

pub(crate) fn owner_excludes(
    source: Option<&crate::session::ExecutionBinding>,
    owner: Option<&crate::session::ConversationBinding>,
    sid: &str,
) -> bool {
    owner
        .filter(|binding| binding.session_id == sid)
        .is_none_or(|binding| binding.excludes_capture(sid, source))
}

/// Runs `cmd` to completion with a deadline and a stdout byte cap, killing it on timeout.
pub(crate) fn run_with_timeout_limit(
    cmd: std::process::Command,
    timeout: Duration,
    label: &str,
    max_stdout_bytes: usize,
) -> Result<Vec<u8>> {
    capture_stdout(
        cmd,
        std::time::Instant::now() + timeout,
        label,
        max_stdout_bytes,
        false,
    )
}

/// The caller's deadline covers command execution and stdout delivery.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn run_with_deadline_limit(
    cmd: std::process::Command,
    deadline: std::time::Instant,
    label: &str,
    max_stdout_bytes: usize,
) -> Result<Vec<u8>> {
    capture_stdout(cmd, deadline, label, max_stdout_bytes, true)
}

fn capture_stdout(
    mut cmd: std::process::Command,
    deadline: std::time::Instant,
    label: &str,
    max_stdout_bytes: usize,
    require_complete_stdout: bool,
) -> Result<Vec<u8>> {
    anyhow::ensure!(std::time::Instant::now() < deadline, "{} timed out", label);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn '{}'", label))?;

    let stdout_pipe = child.stdout.take().expect("piped child stdout");
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let result = stdout_pipe
            .take(max_stdout_bytes.saturating_add(1) as u64)
            .read_to_end(&mut buf);
        let _ = stdout_tx.send((buf, result));
    });

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(anyhow::anyhow!("{} timed out", label));
                }
                std::thread::sleep(Duration::from_millis(50).min(deadline - now));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow::anyhow!("Failed to wait on {}: {}", label, error));
            }
        }
    };

    // A grandchild holding the stdout pipe would block the drain forever, so it
    // is bounded by the remaining deadline and the reader thread is left detached.
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let stdout = stdout_rx.recv_timeout(remaining);
    let stdout_bytes = if require_complete_stdout {
        let (bytes, result) = stdout
            .with_context(|| format!("Failed to collect {} stdout before deadline", label))?;
        result.with_context(|| format!("Failed to read {} stdout", label))?;
        bytes
    } else {
        stdout.map(|(bytes, _)| bytes).unwrap_or_default()
    };
    if stdout_bytes.len() > max_stdout_bytes {
        anyhow::bail!("{} exceeded its stdout limit", label);
    }
    if !status.success() {
        anyhow::bail!("{} command failed", label);
    }
    Ok(stdout_bytes)
}

#[cfg(test)]
pub(super) mod test_support {
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    #[cfg(unix)]
    pub(crate) fn open_fifo_guard(path: &Path) -> std::fs::File {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .unwrap()
    }

    #[cfg(unix)]
    pub(crate) fn make_fifo(path: &Path) {
        nix::unistd::mkfifo(
            path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
    }

    pub(crate) fn capture_floor(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    pub(crate) fn set_mtime_ms(path: &Path, millis: u64) {
        std::fs::File::open(path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(millis)),
            )
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn canonicalize_or_raw_normalizes_deleted_dirs_lexically() {
        assert_eq!(
            canonicalize_or_raw("/nonexistent-aoe-test/decoy/../wt"),
            canonicalize_or_raw("/nonexistent-aoe-test/wt"),
        );
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("x")).unwrap();
        let spelled = temp.path().join("x").join("..");
        assert_eq!(
            canonicalize_or_raw(&spelled),
            std::fs::canonicalize(temp.path()).unwrap()
        );
    }

    /// The resolver normalizes the existing prefix of a path and re-appends
    /// the missing leaf, so a path spelled through a symlink names the same
    /// directory as the resolved spelling. Callers key on this: a caller that
    /// spells a path one way must not silently disagree with a probe that
    /// spells it the other way.
    #[test]
    fn canonicalize_or_raw_resolves_a_symlinked_prefix_for_a_missing_leaf() {
        let temp = tempfile::tempdir().unwrap();
        let alias = temp.path().join("alias");
        let real = temp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert_eq!(
            canonicalize_or_raw(alias.join("gone")),
            canonicalize_or_raw(real.join("gone")),
            "a path spelled through a symlink must name the resolved leaf"
        );
    }

    #[test]
    #[serial_test::serial]
    fn parked_conversation_exclusion_survives_alias_config_changes() {
        const PROFILE: &str = "capture-parked-alias-test";
        let app = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
        let mut config = crate::session::Config::default();
        config
            .session
            .agent_detect_as
            .insert("claude-personal".to_string(), "claude".to_string());
        crate::tmux::status_rules::install_from_config(PROFILE, &config);

        let project = "/tmp/capture-parked-alias";
        let parked_sid = "88888888-8888-4888-8888-888888888888";
        let mut peer = crate::session::Instance::new("peer", project);
        peer.source_profile = PROFILE.to_string();
        peer.tool = "codex".to_string();
        peer.prior_tool_session_ids.insert(
            "claude-personal".to_string(),
            crate::session::instance::PriorToolSession {
                agent_session_id: Some(parked_sid.to_string()),
                agent_session_binding: None,
                pi_session_path: None,
                acp_session_id: None,
            },
        );
        let storage = crate::session::Storage::new_unwatched(PROFILE).unwrap();
        storage
            .update(|instances, groups| {
                *instances = vec![peer.clone()];
                *groups =
                    crate::session::GroupTree::new_with_groups(instances, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();
        // Ownership must survive the alias being removed before the peer swaps back.
        crate::tmux::status_rules::install_from_config(PROFILE, &crate::session::Config::default());

        let exclusions = compose_exclusion_with_persisted_peers(
            "current",
            project,
            &storage.load().unwrap(),
            &HashSet::new(),
            None,
        );
        assert!(exclusions.contains(parked_sid));
    }

    #[test]
    fn test_is_valid_session_id() {
        for valid in [
            "abc-123",
            "session_id.v2",
            "a",
            "ABC-def_123.456",
            "20260429_193246_adcddd",
        ] {
            assert!(is_valid_session_id(valid), "{valid}");
        }
        let too_long = "x".repeat(257);
        for invalid in [
            "",
            "-looks-like-an-option",
            "bad id!@#",
            "semi;colon",
            "back`tick",
            "path/slash",
            too_long.as_str(),
        ] {
            assert!(!is_valid_session_id(invalid), "{invalid}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn deadline_capture_distinguishes_empty_output_from_missing_output() {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("launched");
        let mut expired = std::process::Command::new("sh");
        expired
            .args(["-c", "printf launched > \"$1\"", "sh"])
            .arg(&marker);
        let error = run_with_deadline_limit(expired, Instant::now(), "expired", 1024).unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(
            !marker.exists(),
            "an expired budget must not start a command"
        );

        let mut empty = std::process::Command::new("sh");
        empty.args(["-c", ":"]);
        assert!(
            run_with_timeout_limit(empty, Duration::from_secs(2), "empty", 1024)
                .unwrap()
                .is_empty()
        );

        for strict in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let fifo = directory.path().join("release");
            let fifo_name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);
            let _reader = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo)
                .unwrap();
            let mut release = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
            let finished = directory.path().join("stdout-closed");
            let mut command = std::process::Command::new("sh");
            command
                .args([
                    "-c",
                    "(IFS= read -r release < \"$1\"; exec 1>&-; : > \"$2\") & printf done",
                    "sh",
                ])
                .arg(&fifo)
                .arg(&finished);
            let timeout = Duration::from_millis(500);
            let result = if strict {
                run_with_deadline_limit(command, Instant::now() + timeout, "held-pipe", 1024)
            } else {
                run_with_timeout_limit(command, timeout, "held-pipe", 1024)
            };
            writeln!(release, "release").unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !finished.exists() {
                assert!(
                    Instant::now() < deadline,
                    "the pipe holder must close stdout"
                );
                std::thread::yield_now();
            }
            if strict {
                let error = result.expect_err("missing stdout must not certify an empty census");
                assert!(
                    error.to_string().contains("stdout before deadline"),
                    "{error}"
                );
            } else {
                assert!(
                    result.unwrap().is_empty(),
                    "legacy capture tolerates a held pipe"
                );
            }
        }
    }
}
