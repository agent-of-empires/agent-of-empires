//! A host package can attest the launcher it installs, but not a runtime override.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::session::{AnchoredDir, ExecutionBinding};

const PACKAGE_BIN: Option<&str> = option_env!("AOE_PACKAGED_ACP_ADAPTERS_DIR");

/// The package's own launcher fixes the Node and CLI paths; neither is selected from PATH.
/// Compare the program the runner is about to execute, not the requested adapter name.
pub(super) fn launcher(
    config: &super::SpawnConfig,
    program: &Path,
    runner: &std::process::Command,
    agent_env: &[(String, String)],
) -> Option<PathBuf> {
    let package_bin = PACKAGE_BIN.map(PathBuf::from);
    #[cfg(any(test, debug_assertions))]
    let package_bin = super::test_helpers::SDK_TEST_OPTIONS
        .try_with(|slot| slot.lock().ok()?.as_ref()?.packaged_adapter_dir.clone())
        .ok()
        .flatten()
        .or(package_bin);
    let package_bin = package_bin.filter(|dir| dir.is_absolute())?;
    if config.sandbox_info.is_some()
        || config.proxy.is_some()
        || config.degraded.is_some()
        || config.admitted.is_some()
        || config.wrapper_substitution.is_some()
        || program != package_bin.join(&config.spec.command)
    {
        return None;
    }
    let adapter = config.spec.adapter_ref()?;
    if !matches!(adapter, crate::acp::adapters::AdapterRef::Core(_)) {
        return None;
    }
    let cli = adapter.agent_cli()?;
    let registry = crate::acp::AgentRegistry::with_defaults();
    let builtin = registry.builtin_row(&config.agent_key)?;
    if config.spec != builtin.spec
        || config
            .store_agent()
            .map(crate::session::capture::store::native_name)
            != builtin.paired_tool.as_deref()
        || config.launch_store()?.transcript_layout()?.suffix != ".jsonl"
        || !std::fs::symlink_metadata(program).ok()?.is_file()
        || program.canonicalize().ok()?.as_path() != program
    {
        return None;
    }
    let redirects = |name: &str| {
        name == cli.env.as_ref()
            || matches!(name, "NODE_OPTIONS" | "NODE_PATH" | "BASH_ENV" | "ENV")
            || name.starts_with("LD_")
            || name.starts_with("DYLD_")
    };
    if runner
        .get_envs()
        .any(|(key, value)| value.is_some() && key.to_str().is_none_or(redirects))
        || agent_env.iter().any(|(key, _)| redirects(key))
    {
        return None;
    }
    Some(program.to_owned())
}

/// Only an attested prebuilt route records its immutable launcher configuration here.
/// The snapshot and this configuration travel together in the original receipt.
pub(crate) fn launcher_configuration(binding: &ExecutionBinding) -> Option<&Path> {
    let [launcher] = binding.configuration.as_slice() else {
        return None;
    };
    (binding.filesystem == "host"
        && binding.cwd_filesystem == "host"
        && launcher.filesystem == "host"
        && launcher.path.is_absolute()
        && crate::acp::adapters::lookup(launcher.path.file_name()?.to_str()?).is_some())
    .then_some(launcher.path.as_path())
}

/// A retained Load must still use an attested launcher and the bound store. Check at
/// physical birth, after the row and live environment have both been resolved.
pub(super) fn verify_load(
    row: Option<&crate::session::Instance>,
    sid: Option<&str>,
    current: Option<&ExecutionBinding>,
) -> Result<(), super::AcpError> {
    let Some(sid) = sid else {
        return Ok(());
    };
    let recorded = row
        .filter(|row| row.acp_session_id.as_deref() == Some(sid))
        .and_then(|row| row.acp_store_binding.as_deref())
        .filter(|binding| {
            binding.session_id == sid
                && binding.provenance == crate::session::ConversationProvenance::Observed
        })
        .and_then(|binding| binding.execution.as_ref())
        .filter(|store| launcher_configuration(store).is_some());
    if recorded.is_some_and(|recorded| {
        !current.is_some_and(|current| {
            launcher_configuration(current) == launcher_configuration(recorded)
                && current.agent == recorded.agent
                && current.stores == recorded.stores
        })
    }) {
        return Err(super::AcpError::Spawn(
            "The agent did not start because its packaged launcher or conversation folder changed. Restore the package and try again. Your saved conversation was not replaced."
                .into(),
        ));
    }
    Ok(())
}

/// Check a bounded tail in the exact launch cwd, including records after the reply.
/// A malformed record, different conversation or missing latest reply refuses the save.
pub(super) fn transcript_saved(
    dir: &AnchoredDir,
    relative: &Path,
    sid: &str,
    reply_id: &str,
) -> bool {
    const TAIL_BYTES: u64 = 128 * 1024;
    let read = || -> Option<bool> {
        let mut file = dir.open_file(relative, false).ok()?;
        let size = file.metadata().ok()?.len();
        let start = size.saturating_sub(TAIL_BYTES);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(size - start)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 != size - start || file.metadata().ok()?.len() != size {
            return None;
        }
        let body = bytes.strip_suffix(b"\n")?;
        let mut lines = body.split(|byte| *byte == b'\n');
        if start > 0 {
            lines.next(); // The first record may start before the bounded read.
        }
        let mut has_reply = false;
        for line in lines.filter(|line| !line.iter().all(u8::is_ascii_whitespace)) {
            let record: serde_json::Value = serde_json::from_slice(line).ok()?;
            if !record.is_object() {
                return None;
            }
            if matches!(
                record.get("type").and_then(serde_json::Value::as_str),
                Some("user" | "assistant")
            ) && record
                .get("isSidechain")
                .and_then(serde_json::Value::as_bool)
                != Some(true)
            {
                if record.get("sessionId")?.as_str()? != sid {
                    return None;
                }
                has_reply |= record["type"] == "assistant"
                    && record
                        .pointer("/message/id")
                        .and_then(serde_json::Value::as_str)
                        == Some(reply_id)
                    && record
                        .pointer("/message/content")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|blocks| {
                            blocks.iter().any(|block| {
                                block["type"] == "text"
                                    && block["text"].as_str().is_some_and(|text| !text.is_empty())
                            })
                        });
            }
        }
        Some(has_reply)
    };
    read() == Some(true)
}
