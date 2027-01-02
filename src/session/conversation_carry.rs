//! Carrying a conversation when a restart swaps only which account an agent
//! runs as.
//!
//! `[session.agent_config_dir]` gives one agent several tool names, one per
//! account. Swapping between them changes the agent's config root, so the
//! transcript the outgoing account wrote is invisible to the incoming one and
//! the agent comes up on an empty conversation even though its session id is
//! still valid (#4030). Copying the transcript into the incoming account's
//! root is what makes `--resume <sid>` reach it there.
//!
//! The copy is bounded to swaps that keep the same built-in agent, one that declares where
//! its transcripts sit. A different agent cannot read them, and `Instance::swap_tool`
//! parks the outgoing ids for it.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use aoe_plugin_api::agent_integration::{AgentStoreDeclaration, TranscriptLayout};
use nix::errno::Errno;

use crate::agents::{native_definition, AgentDef};
use crate::session::anchored_fs::missing_or_hostile;
use crate::session::capture::is_valid_session_id;
use crate::session::capture::store::{
    host_store, regular_transcripts, transcript_layout, transcript_name, transcripts_by_id,
};
use crate::session::config::container_config;
use crate::session::config::profile_config::resolve_config_or_warn;
use crate::session::{
    AnchoredDir, ConversationBinding, ConversationProvenance, ExecutionBinding, Instance,
};

/// Claude refuses to open a transcript it cannot fit in memory long before
/// this, so the cap only exists to keep [`AnchoredDir::open_regular`] bounded.
const TRANSCRIPT_MAX_BYTES: usize = 2 * 1024 * 1024 * 1024;

const NOT_SWITCHED: &str = "Could not copy your conversation to the new account, so the account \
     was not switched. Restart the session to keep using the current account, or try switching \
     again.";
const HELPER_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });
const HELPER_MOUNT: &str = "/aoe-source";
/// Arguments: the mounted store, the layout's folder, the file name and the size limit.
/// Exits 10 with no file, 11 for one that is not regular and 12 for one over the limit.
/// The path is checked on the opened descriptor, since the source's sandbox can swap it.
/// Opening a pipe swapped in there would block, so a signal ends it.
const HELPER_SCRIPT: &str = r#"
root=$1 prefix=$2 leaf=$3 max=$4
base=$root${prefix:+/$prefix}
best= odd=
if [ ! -L "$base" ]; then
  for dir in "$base"/* "$base"/.[!.]* "$base"/..?*; do
    [ -L "$dir" ] && continue
    file=$dir/$leaf
    if [ -L "$file" ]; then odd=1; continue; fi
    [ -e "$file" ] || continue
    if [ ! -f "$file" ]; then odd=1; continue; fi
    if [ -z "$best" ] || [ "$file" -nt "$best" ]; then best=$file; fi
  done
fi
if [ -z "$best" ]; then
  [ -n "$odd" ] && exit 11
  exit 10
fi
trap 'exit 1' TERM
(sleep 3; kill -TERM $$) >/dev/null 2>&1 &
exec 3<"$best" || exit 1
kill $! 2>/dev/null
trap - TERM
[ -f /proc/self/fd/3 ] && [ "$(readlink /proc/self/fd/3)" = "$best" ] || exit 11
modified=$(stat -L -c %Y /proc/self/fd/3) || exit 1
size=$(stat -L -c %s /proc/self/fd/3) || exit 1
[ "$size" -le "$max" ] || exit 12
printf '\0%s\0%s\0%s\0' "${best#"$root"/}" "$size" "$modified" >&2
exec head -c "$size" <&3
"#;

/// A planned copy of one session's transcript from the outgoing account's
/// agent config root into the incoming account's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationCarry {
    agent: &'static str,
    layout: TranscriptLayout<'static>,
    source_root: PathBuf,
    target_root: PathBuf,
    session_ids: Vec<String>,
    /// A failed copy refuses the launch instead of starting a fresh conversation.
    required: bool,
    /// Planned with one shared root and no known binding: at most a reserved id to move, so
    /// unless `required` it never refuses, even once the outgoing pane's report makes it known.
    reserved_only: bool,
}

/// The agent whose conversation `tool` holds. A plugin takeover hides the built-in from
/// listings, so fall back to its native identity.
fn carry_agent(profile: &str, tool: &str, detect_as: &str) -> Option<&'static AgentDef<'static>> {
    crate::session::resolved_agent_for(profile, tool, detect_as).or_else(|| {
        native_definition(tool).or_else(|| {
            native_definition(&crate::tmux::status_rules::effective_detect_as(
                profile, tool, detect_as,
            ))
        })
    })
}

/// Whether restarting on `new_tool` changes only which account the same agent
/// runs as, rather than the agent itself.
///
/// Both sides resolve through the same registry lookup a launch uses, so a
/// tool named after a built-in, a `custom_agents` entry aliased with
/// `agent_detect_as`, and a built-in reached under its own name all compare
/// on the built-in they land on. An unresolvable side answers `false`: with no
/// agent to compare, AoE cannot claim the conversation transports.
pub fn is_account_swap(
    current_profile: &str,
    current_tool: &str,
    current_detect_as: &str,
    new_profile: &str,
    new_tool: &str,
) -> bool {
    if current_tool == new_tool {
        return false;
    }
    let from = carry_agent(current_profile, current_tool, current_detect_as);
    let to = carry_agent(new_profile, new_tool, "");
    match (from, to) {
        (Some(from), Some(to)) => from.name == to.name,
        _ => false,
    }
}

/// Why this row has no conversation AoE could carry, whichever tool the restart picks.
///
/// Sandboxed rows still on the shared store layout are excluded: their store
/// moves to its private location during the next launch, after the point a
/// restart could seed it, so a copy staged beforehand would land beside the
/// move rather than in it.
fn carry_ineligibility(instance: &Instance) -> Option<&'static str> {
    // Registry semantics, like `is_account_swap`: the carry moves a
    // transcript for any alias of a transcript-carrying agent, regardless of
    // how the launch command resolves. Native execution identity is a
    // launch-time contract, not a carry-time one.
    if !carry_agent(
        &instance.source_profile,
        &instance.tool,
        &instance.detect_as,
    )
    .is_some_and(|agent| transcript_layout(agent.name).is_some())
    {
        Some("the agent declares no transcript layout")
    } else if instance.sandbox_store_move_pending() {
        Some("the sandbox store move is pending")
    } else if conversation_ids(instance).is_empty() {
        Some("no conversation id is recorded")
    } else {
        None
    }
}

/// What a restart does with the conversation when it changes the tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSwap {
    /// Park the outgoing tool's ids under its name and pick up whatever was
    /// parked for the incoming one. Where a swap lands unless every part of a
    /// carry holds, starting with the new tool running the same agent. Carries the one
    /// that didn't, for the log.
    Park(&'static str),
    /// Keep the conversation: only the account changed. Carries the copy that
    /// puts the transcript where the incoming account looks for it, unless
    /// both accounts share one config root and no id is only reserved.
    KeepConversation(Option<ConversationCarry>),
}

/// Decide the swap, reading `instance` in its pre-swap state.
///
/// [`ToolSwap::KeepConversation`] needs every part of the carry to hold, not
/// just the classification: keeping a session id the incoming account has no
/// transcript for would resume into nothing and lose the id the parking swap
/// would have kept. Anything unresolvable therefore parks.
pub fn classify(instance: &Instance, new_profile: &str, new_tool: &str) -> ToolSwap {
    classify_restart(instance, new_profile, new_tool, None)
}

/// [`classify`] for a restart that also replaces the stored command with `command`.
pub fn classify_restart(
    instance: &Instance,
    new_profile: &str,
    new_tool: &str,
    command: Option<&str>,
) -> ToolSwap {
    let launched = launched_account(instance);
    let same_agent = || {
        matches!(
            (
                carry_agent(
                    &instance.source_profile,
                    &instance.tool,
                    &instance.detect_as,
                ),
                carry_agent(new_profile, new_tool, ""),
            ),
            (Some(from), Some(to)) if from.name == to.name
        )
    };
    let repair = launched.is_some() && new_tool == instance.tool && same_agent();
    let known: Vec<_> = [&instance.agent_session_binding, &instance.resume_binding]
        .into_iter()
        .flatten()
        .filter(|binding| binding.is_known())
        .collect();
    if !(repair
        || is_account_swap(
            &instance.source_profile,
            &instance.tool,
            &instance.detect_as,
            new_profile,
            new_tool,
        ))
    {
        return ToolSwap::Park("the tools don't run the same agent");
    }
    if let Some(reason) = carry_ineligibility(instance) {
        return ToolSwap::Park(reason);
    }
    // Only ACP resumes under a launch that declares no `resume`.
    if !instance.is_structured() {
        let mut swapped = instance.clone();
        swapped.source_profile = new_profile.to_owned();
        swapped.swap_account_from(new_tool, launched.is_some());
        if let Some(command) = command {
            command.clone_into(&mut swapped.command);
        }
        if !swapped.declaration_resumes() {
            return ToolSwap::Park("the new launch can't resume");
        }
    }
    // An earlier sidecar launch recorded no store: refuse before the pane is stopped.
    if known.iter().any(|binding| {
        let execution = binding.execution.as_ref();
        execution.is_some_and(|execution| execution.stores.is_empty())
    }) {
        return ToolSwap::Park("the conversation was recorded without its store");
    }
    let (Some(agent), Some(home)) = (
        carry_agent(
            &instance.source_profile,
            &instance.tool,
            &instance.detect_as,
        ),
        dirs::home_dir(),
    ) else {
        return ToolSwap::Park("the agent or home directory is unknown");
    };
    let Some(layout) = transcript_layout(agent.name) else {
        return ToolSwap::Park("the agent declares no transcript layout");
    };
    let (Some(source_root), Some(target_root)) = (
        config_root(
            instance,
            &instance.effective_profile(),
            launched.unwrap_or(&instance.tool),
            agent,
            &home,
        ),
        config_root(instance, new_profile, new_tool, agent, &home),
    ) else {
        return ToolSwap::Park("a config directory doesn't resolve");
    };
    let reserved_only = source_root == target_root && known.is_empty();
    // Only `run_for` knows the incoming store, and the outgoing pane may still write a
    // reserved id, so neither is asked here.
    let bindings = [&instance.agent_session_binding, &instance.resume_binding];
    let reserved = bindings.into_iter().flatten().any(|binding| {
        binding.provenance == ConversationProvenance::Preallocated && binding.execution.is_some()
    });
    if reserved_only && !reserved {
        return ToolSwap::KeepConversation(None);
    }
    ToolSwap::KeepConversation(Some(ConversationCarry {
        agent: agent.name,
        layout,
        source_root,
        target_root,
        session_ids: conversation_ids(instance),
        required: false,
        reserved_only,
    }))
}

#[cfg(test)]
#[test]
#[serial_test::serial]
fn shared_account_roots_carry_the_selected_external_store() {
    let _app = crate::session::test_support::isolate_app_dir();
    let stub = tempfile::tempdir().unwrap();
    let _claude = crate::session::test_support::install_login_shell_path_command(
        stub.path(),
        "claude",
        "#!/bin/sh\nexit 1\n",
    );
    let home = dirs::home_dir().unwrap();
    let app = crate::session::get_app_dir().unwrap();
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("config.toml"),
        "[session.agent_detect_as]\na = \"claude\"\nb = \"claude\"\n\
         [session.agent_config_dir]\na = \"~/shared\"\nb = \"~/shared\"\n",
    )
    .unwrap();
    let profile = crate::session::config::effective_profile("");
    let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
    crate::session::config::profile_config::resolve_config_or_warn(&profile);
    let project = home.join("project");
    let source = home.join("external");
    std::fs::create_dir_all(&project).unwrap();
    let sid = "11111111-2222-3333-4444-555555555555";
    let relative = Path::new("projects")
        .join(crate::session::capture::encode_claude_project_path(
            &project.to_string_lossy(),
        ))
        .join(format!("{sid}.jsonl"));
    std::fs::create_dir_all(source.join(relative.parent().unwrap())).unwrap();
    std::fs::write(source.join(&relative), "selected conversation\n").unwrap();
    let mut instance = Instance::new("carry", project.to_str().unwrap());
    instance.source_profile = profile.clone();
    instance.tool = "a".into();
    instance.command = "claude".into();
    instance.detect_as = "claude".into();
    instance.agent_session_id = Some(sid.into());
    instance.agent_session_binding = Some(crate::session::ConversationBinding {
        session_id: sid.into(),
        provenance: crate::session::ConversationProvenance::Asserted,
        transcript_path: None,
        execution: Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec![source],
            configuration: vec![],
            cwd: project,
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        }),
    });
    let swap = classify(&instance, &profile, "b");
    let ToolSwap::KeepConversation(Some(carry)) = swap else {
        panic!("the selected external store still requires a carry");
    };
    instance.swap_account("b");
    carry.run_for(&mut instance).unwrap();
    let destination = home.join("shared");
    assert_eq!(
        std::fs::read_to_string(destination.join(relative)).unwrap(),
        "selected conversation\n",
    );
    assert_eq!(
        instance
            .agent_session_binding
            .as_ref()
            .unwrap()
            .execution
            .as_ref()
            .unwrap()
            .stores,
        vec![destination.canonicalize().unwrap()],
    );
    assert_eq!(
        instance
            .agent_session_binding
            .as_ref()
            .unwrap()
            .execution
            .as_ref()
            .unwrap()
            .exported_default_store,
        None,
        "a carry must not decide store export; only an attested launch may",
    );
}

/// An isolated app with `agent` on `~/source` and its alias `b` on `~/destination`.
#[cfg(test)]
fn two_accounts(agent: &str) -> (impl Sized, PathBuf, String) {
    let app_dir = crate::session::test_support::isolate_app_dir();
    let stub = tempfile::tempdir().unwrap();
    let binary = crate::session::test_support::install_login_shell_path_command(
        stub.path(),
        agent,
        "#!/bin/sh\nexit 1\n",
    );
    let home = dirs::home_dir().unwrap();
    let app = crate::session::get_app_dir().unwrap();
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("config.toml"),
        format!(
            "[session.agent_detect_as]\nb = \"{agent}\"\n\
             [session.agent_config_dir]\n{agent} = \"~/source\"\nb = \"~/destination\"\n"
        ),
    )
    .unwrap();
    let profile = crate::session::config::effective_profile("");
    let registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
    crate::session::config::profile_config::resolve_config_or_warn(&profile);
    ((registry, binary, stub, app_dir), home, profile)
}

/// [`two_accounts`] of `claude`, which a plugin holds.
#[cfg(test)]
fn takeover_accounts(launch: &str) -> (impl Sized, PathBuf, String) {
    let (accounts, home, profile) = two_accounts("claude");
    let plugin = crate::plugin::agent_integration::tests::take_over_claude_with_its_store(launch);
    ((plugin, accounts), home, profile)
}

/// A takeover that captures through its extension records the declared store, so it carries.
#[cfg(test)]
#[test]
#[serial_test::serial]
fn a_sidecar_takeover_of_claude_carries_account_swaps() {
    let (_guards, home, profile) = takeover_accounts(
        "[agent_integrations.launch.resume]\nkind = \"flag\"\nflag = \"--resume\"\n\
         [agent_integrations.launch.capture]\nbackend = \"extension_sidecar\"\n\
         host = \"pane_scoped\"\nsandbox = \"unsupported\"\n",
    );
    let layout = transcript_layout("claude").unwrap();
    let cwd = crate::session::capture::canonicalize_or_raw(&home);
    let at = |root: &str| {
        let cwd = cwd.to_string_lossy();
        crate::session::capture::store::transcript_path(layout, &home.join(root), &cwd, "sid")
    };
    std::fs::create_dir_all(at("source").parent().unwrap()).unwrap();
    std::fs::write(at("source"), "sid").unwrap();
    let mut row = Instance::new("sidecar", home.to_str().unwrap());
    row.source_profile = profile.clone();
    row.tool = "claude".into();
    row.command = "claude".into();
    row.agent_session_id = Some("sid".into());
    let binding = row.asserted_resume_binding("sid", Some(&home.join("source")));
    row.agent_session_binding = Some(binding.expect("--store binds under the takeover"));
    let recorded = row.clone();
    // There and back.
    for (tool, root) in [("b", "destination"), ("claude", "source")] {
        let swap = classify(&row, &profile, tool);
        let ToolSwap::KeepConversation(Some(carry)) = swap else {
            panic!("{tool} must carry, got {swap:?}");
        };
        row.swap_account(tool);
        assert!(carry.run_for(&mut row).unwrap());
        assert_eq!(std::fs::read_to_string(at(root)).unwrap(), "sid");
        let binding = row.agent_session_binding.as_ref().unwrap();
        let stores = &binding.execution.as_ref().unwrap().stores;
        assert_eq!(stores, &[home.join(root).canonicalize().unwrap()]);
    }
    // An earlier sidecar launch recorded no store, so there is nothing to relocate from.
    let mut row = recorded;
    let binding = row.agent_session_binding.as_mut().unwrap();
    binding.execution.as_mut().unwrap().stores.clear();
    let swap = classify(&row, &profile, "b");
    assert!(matches!(swap, ToolSwap::Park(_)), "{swap:?}");
}

#[cfg(test)]
#[test]
#[serial_test::serial]
fn a_resume_less_takeover_carries_only_a_structured_row_onto_claude() {
    use crate::session::View::{Structured, Terminal};
    let (_guards, home, profile) = takeover_accounts("");
    let sid = "11111111-2222-3333-4444-555555555555";
    let mut row = Instance::new("resume-less", home.to_str().unwrap());
    row.source_profile = profile.clone();
    row.agent_session_id = Some(sid.into());
    row.acp_session_id = Some(sid.into());
    let check = |row: &mut Instance, tool: &str, command: &str, to: &str, carries: bool| {
        row.tool = tool.into();
        row.detect_as = if tool == "b" { "claude" } else { "" }.into();
        row.command = command.into();
        let swap = classify(row, &profile, to);
        let kept = matches!(swap, ToolSwap::KeepConversation(Some(_)));
        assert_eq!(kept, carries, "{tool} {command:?} to {to}: {swap:?}");
    };
    // A swap, then the repair of a row whose worker still runs as `b`.
    check(&mut row, "b", "", "claude", false);
    row.agent_name = Some("b".into());
    check(&mut row, "claude", "", "claude", false);
    row.runtime = Structured;
    check(&mut row, "claude", "", "claude", true);
    let agents = crate::acp::AgentRegistry::with_defaults();
    assert!(row.acp_transcript_cli_resumable(&agents, "claude"));
    assert!(!row.terminal_resumes_acp_transcript(&agents, "claude"));
    (row.runtime, row.agent_name) = (Terminal, None);
    // The alias runs the built-in, and so does a command that isn't the declared one.
    check(&mut row, "claude", "claude", "b", true);
    check(&mut row, "b", "claude --model sonnet", "claude", true);
    // An overridden command launches without the declaration, so it resumes.
    crate::session::config::update_config(|config| {
        let overrides = &mut config.session.agent_command_override;
        overrides.insert("claude".into(), "claude".into());
    })
    .unwrap();
    check(&mut row, "b", "", "claude", true);
}

#[cfg(test)]
#[test]
#[serial_test::serial]
fn a_takeover_of_claude_hands_a_structured_row_back_to_its_store() {
    let (_guards, home, profile) = takeover_accounts("");
    let sid = "11111111-2222-3333-4444-555555555555";
    let source = home.join("source");
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let layout = transcript_layout("claude").unwrap();
    let cwd = crate::session::capture::canonicalize_or_raw(&project);
    let path = crate::session::capture::store::transcript_path(
        layout,
        &source,
        &cwd.to_string_lossy(),
        sid,
    );
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "conversation\n").unwrap();
    let mut instance = Instance::new("handoff", project.to_str().unwrap());
    instance.source_profile = profile;
    instance.tool = "claude".into();
    instance.command = "claude".into();
    instance.runtime = crate::session::View::Structured;
    let observed = instance
        .asserted_resume_binding(sid, Some(&source))
        .unwrap()
        .execution;
    instance.acp_session_id = Some(sid.into());
    let agents = crate::acp::AgentRegistry::with_defaults();
    let mut choice = instance.conversation_state();
    choice.establish_acp_identity(
        sid,
        observed.as_ref(),
        false,
        false,
        Some(instance.acp_transcript_cli_resumable(&agents, "claude")),
    );
    instance.adopt_conversation_state(choice);
    let state = instance.terminal_keep_context_state(None).unwrap();
    assert_eq!(
        state.binding.unwrap().execution.unwrap().stores,
        [source.canonicalize().unwrap()]
    );
}

/// A second agent with a declared store carries end to end, on its own layout.
#[cfg(all(test, debug_assertions))]
#[test]
#[serial_test::serial]
fn another_agent_with_a_declared_store_carries_its_conversation() {
    let _env = crate::session::test_support::EnvGuard::set(&[("AOE_E2E_FAKE_AGENT", "1")]);
    let (_guards, home, profile) = two_accounts("fake-agent");
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let layout = transcript_layout("fake-agent").expect("a declared store");
    let cwd = crate::session::capture::canonicalize_or_raw(&project);
    let at = |root: &str| {
        let cwd = cwd.to_string_lossy();
        crate::session::capture::store::transcript_path(layout, &home.join(root), &cwd, "sid-a")
    };
    std::fs::create_dir_all(at("source").parent().unwrap()).unwrap();
    std::fs::write(at("source"), "thread\n").unwrap();
    let mut instance = Instance::new("carry", project.to_str().unwrap());
    instance.source_profile = profile.clone();
    instance.tool = "fake-agent".into();
    instance.command = "fake-agent".into();
    instance.agent_session_id = Some("sid-a".into());
    instance.agent_session_binding = Some(ConversationBinding {
        session_id: "sid-a".into(),
        provenance: crate::session::ConversationProvenance::Asserted,
        transcript_path: None,
        execution: Some(instance.attested_carry_destination().unwrap()),
    });

    let swap = classify(&instance, &profile, "b");
    let ToolSwap::KeepConversation(Some(carry)) = swap else {
        panic!("an account swap must plan a carry, got {swap:?}");
    };
    instance.swap_account("b");
    assert!(carry.run_for(&mut instance).unwrap());
    assert_eq!(
        std::fs::read_to_string(at("destination")).unwrap(),
        "thread\n"
    );
    let binding = instance.agent_session_binding.unwrap();
    assert_eq!(
        binding.execution.unwrap().stores,
        [home.join("destination").canonicalize().unwrap()]
    );
}

#[cfg(test)]
#[test]
fn a_carry_to_an_unfit_destination_writes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let (source, target) = (temp.path().join("source"), temp.path().join("target"));
    let layout = transcript_layout("claude").unwrap();
    let path = crate::session::capture::store::transcript_path(layout, &source, "/w", "sid");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "x\n").unwrap();
    let execution = |agent: &str, store: &Path| ExecutionBinding {
        agent: agent.into(),
        stores: vec![store.to_path_buf()],
        configuration: vec![],
        cwd: "/w".into(),
        cwd_filesystem: "host".into(),
        filesystem: "host".into(),
        exported_default_store: None,
    };
    let mut bindings = [Some(ConversationBinding {
        session_id: "sid".into(),
        provenance: crate::session::ConversationProvenance::Asserted,
        transcript_path: None,
        execution: Some(execution("claude", &source)),
    })];
    let storeless = ExecutionBinding {
        stores: vec![],
        ..execution("claude", &target)
    };
    for destination in [execution("other", &target), storeless] {
        assert!(relocate_known_bindings(&destination, &mut bindings, layout).is_err());
        assert!(!target.exists());
    }
}

/// A fork onto a tool with another account's store resumes the parent's id
/// there, so the transcript must travel and the child must be recorded on the
/// store it launches on, not the parent's (#4347).
#[cfg(test)]
#[test]
#[serial_test::serial]
fn fork_parent_carry_relocates_a_cross_store_parent() {
    let _app = crate::session::test_support::isolate_app_dir();
    let stub = tempfile::tempdir().unwrap();
    let _claude = crate::session::test_support::install_login_shell_path_command(
        stub.path(),
        "claude",
        "#!/bin/sh\nexit 1\n",
    );
    let home = dirs::home_dir().unwrap();
    let app = crate::session::get_app_dir().unwrap();
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("config.toml"),
        "[session.agent_detect_as]\nb = \"claude\"\n\
         [session.agent_config_dir]\nb = \"~/destination\"\n",
    )
    .unwrap();
    let profile = crate::session::config::effective_profile("");
    let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
    crate::session::config::profile_config::resolve_config_or_warn(&profile);
    let project = home.join("project");
    let source = home.join("source");
    std::fs::create_dir_all(&project).unwrap();
    let sid = "11111111-2222-3333-4444-555555555555";
    let relative = Path::new("projects")
        .join(crate::session::capture::encode_claude_project_path(
            &project.to_string_lossy(),
        ))
        .join(format!("{sid}.jsonl"));
    let parent = |agent: &str| crate::session::ConversationBinding {
        session_id: sid.into(),
        provenance: crate::session::ConversationProvenance::Asserted,
        transcript_path: None,
        execution: Some(crate::session::ExecutionBinding {
            agent: agent.into(),
            stores: vec![source.clone()],
            configuration: vec![],
            cwd: project.clone(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        }),
    };
    let fork = |agent: &str| {
        let mut child = Instance::new("fork", project.to_str().unwrap());
        child.source_profile = profile.clone();
        child.tool = "b".into();
        child.command = "claude".into();
        child.detect_as = "claude".into();
        child.resume_intent = crate::session::ResumeIntent::Fork { from: sid.into() };
        child.resume_binding = Some(parent(agent));
        child
    };
    let stores = |child: &Instance| {
        child
            .resume_binding
            .as_ref()
            .unwrap()
            .execution
            .as_ref()
            .unwrap()
            .stores
            .clone()
    };

    let mut child = fork("claude");
    assert!(
        carry_fork_parent(&mut child).is_err(),
        "a parent with no transcript must refuse the fork, not launch on the wrong store"
    );
    assert_eq!(stores(&child), vec![source.clone()]);

    std::fs::create_dir_all(source.join(relative.parent().unwrap())).unwrap();
    std::fs::write(source.join(&relative), "parent conversation\n").unwrap();
    let mut other_agent = fork("codex");
    carry_fork_parent(&mut other_agent).unwrap();
    assert_eq!(stores(&other_agent), vec![source.clone()]);

    let mut other_child = fork("claude");
    other_child.command = "codex".into();
    carry_fork_parent(&mut other_child)
        .expect("a child the launch will refuse is left to the launch, not refused here");
    assert_eq!(stores(&other_child), vec![source.clone()]);
    assert!(
        !home.join("destination").exists(),
        "nothing is written for a child that cannot be attested"
    );

    carry_fork_parent(&mut child).unwrap();
    let destination = home.join("destination");
    assert_eq!(
        std::fs::read_to_string(destination.join(&relative)).unwrap(),
        "parent conversation\n",
    );
    assert_eq!(stores(&child), vec![destination.canonicalize().unwrap()]);
    assert!(
        source.join(&relative).exists(),
        "the parent keeps its own copy"
    );
}

#[cfg(test)]
#[test]
#[serial_test::serial]
fn carry_preserves_known_conversation_already_in_destination() {
    let _app = crate::session::test_support::isolate_app_dir();
    let stub = tempfile::tempdir().unwrap();
    let _claude = crate::session::test_support::install_login_shell_path_command(
        stub.path(),
        "claude",
        "#!/bin/sh\nexit 1\n",
    );
    let home = dirs::home_dir().unwrap();
    let app = crate::session::get_app_dir().unwrap();
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("config.toml"),
        "[session.agent_detect_as]\na = \"claude\"\nb = \"claude\"\n\
         [session.agent_config_dir]\na = \"~/source\"\nb = \"~/destination\"\n",
    )
    .unwrap();
    let profile = crate::session::config::effective_profile("");
    let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
    crate::session::config::profile_config::resolve_config_or_warn(&profile);
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let sid = "11111111-2222-3333-4444-555555555555";
    let relative = Path::new("projects")
        .join(crate::session::capture::encode_claude_project_path(
            &project.to_string_lossy(),
        ))
        .join(format!("{sid}.jsonl"));
    for (root, contents, seconds) in [
        ("source", "unselected conversation\n", 200),
        ("destination", "selected conversation\n", 100),
    ] {
        let path = home.join(root).join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
            )
            .unwrap();
    }
    let destination = home.join("destination").canonicalize().unwrap();
    let mut instance = Instance::new("carry", project.to_str().unwrap());
    instance.source_profile = profile.clone();
    instance.tool = "a".into();
    instance.command = "claude".into();
    instance.detect_as = "claude".into();
    instance.agent_session_id = Some(sid.into());
    instance.agent_session_binding = Some(crate::session::ConversationBinding {
        session_id: sid.into(),
        provenance: crate::session::ConversationProvenance::Asserted,
        transcript_path: None,
        execution: Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec![destination.clone()],
            configuration: vec![],
            cwd: project,
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        }),
    });
    // An id no binding names, such as an unshared adapter's, travels too.
    let unnamed = relative.with_file_name("adapter-id.jsonl");
    std::fs::write(home.join("source").join(&unnamed), "adapter\n").unwrap();
    instance.acp_session_id = Some("adapter-id".into());
    let ToolSwap::KeepConversation(Some(carry)) = classify(&instance, &profile, "b") else {
        panic!("different configured roots must plan a carry");
    };
    instance.swap_account("b");
    carry.run_for(&mut instance).unwrap();
    assert!(destination.join(unnamed).exists());
    assert_eq!(
        std::fs::read_to_string(destination.join(relative)).unwrap(),
        "selected conversation\n",
        "a newer unselected transcript must not overwrite the selected conversation",
    );
}

#[cfg(test)]
#[test]
#[serial_test::serial]
fn carry_refuses_unproven_destination_before_writing() {
    let _app = crate::session::test_support::isolate_app_dir();
    let home = dirs::home_dir().unwrap();
    let app = crate::session::get_app_dir().unwrap();
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("config.toml"),
        "[session.agent_detect_as]\na = \"claude\"\nb = \"claude\"\nc = \"claude\"\n\
         [session.custom_agents]\na = \"claude\"\nb = \"codex\"\nc = \"opaque-wrapper\"\n\
         [session.agent_config_dir]\na = \"~/source\"\nb = \"~/codex-target\"\nc = \"~/opaque-target\"\n",
    ).unwrap();
    let profile = crate::session::config::effective_profile("");
    let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
    crate::session::config::profile_config::resolve_config_or_warn(&profile);
    let project = home.join("project");
    let source = home.join("source");
    std::fs::create_dir_all(&project).unwrap();
    let sid = "11111111-2222-3333-4444-555555555555";
    let relative = Path::new("projects")
        .join(crate::session::capture::encode_claude_project_path(
            &project.to_string_lossy(),
        ))
        .join(format!("{sid}.jsonl"));
    std::fs::create_dir_all(source.join(relative.parent().unwrap())).unwrap();
    std::fs::write(source.join(&relative), "private Claude conversation\n").unwrap();
    let mut original = Instance::new("carry", project.to_str().unwrap());
    original.source_profile = profile.clone();
    original.tool = "a".into();
    original.command = "claude".into();
    original.detect_as = "claude".into();
    original.agent_session_id = Some(sid.into());
    original.agent_session_binding = Some(crate::session::ConversationBinding {
        session_id: sid.into(),
        provenance: crate::session::ConversationProvenance::Asserted,
        transcript_path: None,
        execution: Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec![source],
            configuration: vec![],
            cwd: project,
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        }),
    });
    let mut violations = Vec::new();
    for (tool, directory, command) in [
        ("b", "codex-target", "codex"),
        ("c", "opaque-target", "opaque-wrapper"),
    ] {
        let mut instance = original.clone();
        if let ToolSwap::KeepConversation(Some(carry)) = classify(&instance, &profile, tool) {
            instance.swap_account(tool);
            instance.command = command.into();
            let result = carry.run_for(&mut instance);
            if result.is_ok() || home.join(directory).exists() {
                violations.push((tool, result.is_ok(), home.join(directory).exists()));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "unproven destinations accepted or written: {violations:?}"
    );
}

#[cfg(test)]
#[test]
fn a_required_carry_refuses_a_project_directory_it_cannot_search() {
    use std::fs::{set_permissions, Permissions};
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("source/projects/-work");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(home.path().join("source/projects/.DS_Store"), "").unwrap();
    let carry = ConversationCarry {
        agent: "claude",
        layout: transcript_layout("claude").unwrap(),
        source_root: home.path().join("source"),
        target_root: home.path().join("target"),
        session_ids: vec!["11111111-2222-3333-4444-555555555555".into()],
        required: true,
        reserved_only: false,
    };
    set_permissions(&project, Permissions::from_mode(0o000)).unwrap();
    let refused = carry.execute();
    set_permissions(&project, Permissions::from_mode(0o700)).unwrap();
    assert!(refused.is_err(), "an unsearched project passed as empty");
    assert!(carry.execute().unwrap().is_empty());
}

/// A restart's copy to the new account failed, so its row goes back to the account it was on.
#[derive(Debug, thiserror::Error)]
#[error("Could not copy your conversation to the new account. Your conversation is safe.")]
pub struct CarryFailed;

impl ConversationCarry {
    /// Point the carry at the conversation the disk row actually holds.
    ///
    /// The plan is built from the TUI's in-memory mirror, but the capture
    /// pollers own `agent_session_id` through CAS writes to disk, so the disk
    /// row can carry a conversation the snapshot had not seen yet. That row is
    /// what the next launch resumes from, which makes it the one whose
    /// transcript has to travel. `persist_tool_swap` reads it under the storage
    /// lock it already takes, so this costs no extra read and opens no race the
    /// swap did not already have. Empty leaves the planned ids alone.
    pub fn retarget(&mut self, session_ids: Vec<String>) {
        if !session_ids.is_empty() {
            self.session_ids = session_ids;
        }
    }

    /// For a restart that must keep its conversation (`require_account_carry`).
    pub fn require(&mut self) {
        self.required = true;
    }

    /// Copy each planned transcript and report per-SID confirmation.
    ///
    /// Legacy best-effort behavior lives in [`Self::run`]: a missing or
    /// oversized source transcript is not an error there, because the launch
    /// falls back to a fresh conversation on its own. Relocating a known
    /// binding needs the opposite contract: the caller must know whether the
    /// transcript the binding names is actually present at the destination.
    pub fn execute(&self) -> Result<HashSet<String>> {
        self.execute_scan(false)
    }

    /// [`Self::execute`]; `whole` also refuses a capped scan before copying anything.
    fn execute_scan(&self, whole: bool) -> Result<HashSet<String>> {
        let source = AnchoredDir::open(&self.source_root)
            .with_context(|| format!("opening {}", self.source_root.display()))?;
        std::fs::create_dir_all(&self.target_root)
            .with_context(|| format!("creating {}", self.target_root.display()))?;
        let target = AnchoredDir::open(&self.target_root)
            .with_context(|| format!("opening {}", self.target_root.display()))?;
        let mut confirmed = HashSet::new();
        for session_id in &self.session_ids {
            let (found, capped) = transcripts_by_id(self.layout, &source, session_id)?;
            // A later segment may lie beyond the cap, even with one found.
            anyhow::ensure!(
                !(whole && capped),
                "the transcripts of {session_id} may exceed the scan"
            );
            let (relatives, mut unknown) = regular_transcripts(found);
            if self.required {
                if let Some(error) = unknown.take() {
                    return Err(error);
                }
            } else if let Some(error) = &unknown {
                tracing::warn!(target: "session.store", error = %format_args!("{error:#}"), "could not search every project for the transcript");
            }
            if relatives.is_empty() {
                anyhow::ensure!(
                    !(self.required && capped),
                    "the transcript of {session_id} may lie beyond the scanned project directories"
                );
                continue;
            }
            let mut copied = true;
            for relative in relatives {
                if !copy_file_confirmed(&source, &target, &relative)? {
                    copied = false;
                }
            }
            // An unsearched directory may hold a newer transcript.
            if copied && unknown.is_none() {
                confirmed.insert(session_id.clone());
            } else {
                anyhow::ensure!(
                    !self.required,
                    "the transcript of {session_id} could not be copied"
                );
            }
        }
        Ok(confirmed)
    }

    /// The launch of `instance` this carry may write for, attested to run the agent it
    /// was planned for.
    pub fn attested_destination(&self, instance: &Instance) -> Result<ExecutionBinding> {
        let destination = instance.attested_carry_destination()?;
        anyhow::ensure!(
            destination.agent == self.agent,
            "conversation carry requires the same agent on both sides"
        );
        Ok(destination)
    }

    pub fn run_for(&self, instance: &mut Instance) -> Result<bool> {
        self.carry_into(instance)
            .map_err(|error| error.context(CarryFailed))
    }

    fn carry_into(&self, instance: &mut Instance) -> Result<bool> {
        // With one shared root the destination only places a reserved id, so it is best effort
        // unless `required`.
        let destination = match self.attested_destination(instance) {
            Ok(destination) if !destination.stores.is_empty() => Some(destination),
            Err(error) if !self.reserved_only => return Err(error),
            attested if self.required => {
                let cause = attested.map_or_else(
                    |error| format!("{error:#}"),
                    |_| "the destination has no store".to_owned(),
                );
                tracing::warn!(target: "session.store", error = %cause, "account switch refused");
                anyhow::bail!(NOT_SWITCHED);
            }
            attested => attested.ok(),
        };
        let fork_parent = instance.unwritten_fork_parent(); // drops a spent parent
        let unwritten_fork = fork_parent.is_some();
        let incoming = destination.as_ref().and_then(|d| d.stores.first());
        // Nothing moves toward a destination that was not attested.
        let (owned, moved) = match incoming {
            Some(target) => self.move_reserved(instance, target)?,
            None => (None, false),
        };
        let Some(destination) = destination.filter(|_| !self.reserved_only) else {
            return Ok(moved);
        };
        // `move_reserved` alone copies the id its recorded store owns.
        let mut planned = self.clone();
        planned
            .session_ids
            .retain(|sid| Some(sid) != owned.as_ref());
        let mut bindings = [
            instance
                .agent_session_binding
                .clone()
                .filter(|_| !unwritten_fork),
            instance.resume_binding.clone(),
        ];
        let relocated = relocate_known_bindings(&destination, &mut bindings, self.layout)?;
        if bindings.iter().flatten().any(|binding| binding.is_known()) {
            // A binding covers only its own id; copy the others too.
            let mut rest = planned.clone();
            rest.session_ids.retain(|id| {
                let mut known = bindings.iter().flatten().filter(|b| b.is_known());
                !known.any(|binding| binding.session_id == *id)
            });
            if let Some(store) = destination.stores.first() {
                rest.target_root.clone_from(store);
            }
            if !rest.session_ids.is_empty() {
                rest.copy_planned()?;
            }
        } else {
            if let Some(parent) = fork_parent {
                let mut carry = self.clone();
                carry.retarget(vec![parent.session_id.clone()]);
                if let Some(store) = destination.stores.first() {
                    carry.target_root.clone_from(store);
                }
                let launched = instance
                    .agent_session_binding
                    .as_ref()
                    .and_then(|child| child.execution.as_ref()?.stores.first());
                if let Some(store) = launched {
                    carry.source_root.clone_from(store);
                }
                anyhow::ensure!(
                    carry.execute()?.contains(&parent.session_id),
                    "could not carry the fork's parent conversation {} to the new account",
                    parent.session_id
                );
            } else {
                planned.copy_planned()?;
            }
        }
        if relocated {
            let [agent, resume] = bindings;
            if !unwritten_fork {
                instance.agent_session_binding = agent;
            }
            instance.resume_binding = resume;
        }
        Ok(moved || relocated)
    }

    /// Points a reserved id that its recorded store would keep at the incoming account's, after
    /// a copy from there; a `required` carry refuses a failed one and moves nothing. A pending
    /// fork's child stays, so its launch still checks that store. Returns the id its recorded
    /// store owns, and whether it moved.
    fn move_reserved(
        &self,
        instance: &mut Instance,
        target: &Path,
    ) -> Result<(Option<String>, bool)> {
        let decides = instance
            .agent_session_binding
            .as_ref()
            .is_some_and(|binding| {
                instance.resume_binding.is_none()
                    && (self.reserved_only
                        || binding.provenance == ConversationProvenance::Preallocated)
                    && instance.recorded_store_decides(binding)
            });
        let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let binding = instance.agent_session_binding.as_mut();
        match binding.and_then(|b| Some((&b.session_id, b.execution.as_mut()?))) {
            Some((sid, execution)) if decides && execution.stores.len() == 1 => {
                if real(&execution.stores[0]) == real(target) {
                    return Ok((Some(sid.clone()), false));
                }
                let mut recorded = self.clone();
                recorded.target_root = target.to_path_buf();
                recorded.source_root.clone_from(&execution.stores[0]);
                recorded.session_ids = vec![sid.clone()];
                if self.required {
                    let copied = (|| {
                        let confirmed = recorded.execute_scan(true)?;
                        anyhow::ensure!(confirmed.contains(sid), "{sid} was not copied");
                        Ok(())
                    })();
                    if let Err(error) = copied {
                        tracing::warn!(
                            target: "session.store",
                            source = %recorded.source_root.display(),
                            error = %format_args!("{error:#}"),
                            "account switch refused"
                        );
                        // The session shows the whole chain, so the cause stays in the log.
                        anyhow::bail!(NOT_SWITCHED);
                    }
                } else {
                    recorded.run();
                }
                execution.stores = vec![target.to_path_buf()];
                execution.exported_default_store = None;
                Ok((Some(sid.clone()), true))
            }
            _ => Ok((None, false)),
        }
    }

    fn copy_planned(&self) -> Result<()> {
        if self.required && !self.session_ids.is_empty() {
            self.execute()
                .context("could not carry the conversation to the new account")?;
        } else {
            self.run();
        }
        Ok(())
    }

    /// Best-effort legacy path: copy what is there, log failures, confirm
    /// nothing. The launch falls back to a fresh conversation the same way it
    /// does for any sid whose transcript is missing.
    pub fn run(&self) {
        if let Err(error) = self.execute() {
            tracing::warn!(
                target: "session.store",
                source = %self.source_root.display(),
                target = %self.target_root.display(),
                error = %format_args!("{error:#}"),
                "could not carry the conversation to the new account; the agent starts fresh there"
            );
        }
    }
}

/// Copy each known binding's transcript into `destination`'s store and repoint
/// the binding at it. The caller attests `destination` first, so an alias that
/// runs another agent or an opaque wrapper never receives the transcript.
/// Resolving it without the source binding keeps the recorded store from
/// masking the configured destination.
fn relocate_known_bindings(
    destination: &ExecutionBinding,
    bindings: &mut [Option<ConversationBinding>],
    layout: TranscriptLayout,
) -> Result<bool> {
    for binding in bindings.iter().flatten() {
        if !binding.is_known() {
            continue;
        }
        let execution = binding.execution.as_ref().expect("known execution");
        ensure_relocatable(execution, destination)?;
    }
    let mut relocated = false;
    for binding in bindings.iter_mut().flatten() {
        if !binding.is_known() {
            continue;
        }
        let execution = binding.execution.as_mut().expect("known execution");
        let source_root = execution.stores[0].canonicalize().with_context(|| {
            format!(
                "opening conversation store {}",
                execution.stores[0].display()
            )
        })?;
        let target_root = destination.stores[0].clone();
        if source_root == target_root {
            // Nothing moves, and the marker is not ours to write: the
            // route is only observed by a launch, which stamps it from
            // the store it really routed to.
            continue;
        }
        std::fs::create_dir_all(&target_root)?;
        let source = AnchoredDir::open(&source_root)?;
        let target = AnchoredDir::open(&target_root)?;
        // Scan by sid rather than encoding a required cwd: in a sandbox
        // the binding carries the physical host cwd while the agent wrote
        // the transcript under the container's cwd namespace, so a
        // cwd-derived path would miss the very file the store holds.
        let (found, _) = transcripts_by_id(layout, &source, &binding.session_id)?;
        let (relatives, unknown) = regular_transcripts(found);
        if let Some(error) = unknown {
            return Err(error);
        }
        anyhow::ensure!(
            !relatives.is_empty(),
            "could not carry conversation {}: no transcript in {}",
            binding.session_id,
            source_root.display()
        );
        for relative in relatives {
            anyhow::ensure!(
                copy_file_confirmed(&source, &target, &relative)?,
                "could not carry transcript {}",
                relative.display()
            );
        }
        execution.stores[0] = target_root;
        relocated = true;
    }
    Ok(relocated)
}

fn ensure_relocatable(execution: &ExecutionBinding, destination: &ExecutionBinding) -> Result<()> {
    anyhow::ensure!(
        execution.filesystem == "host" && execution.stores.len() == 1,
        "conversation carry requires one host-accessible store"
    );
    anyhow::ensure!(
        destination.stores.len() == 1,
        "the incoming launch records no conversation store"
    );
    anyhow::ensure!(
        Instance::execution_matches_destination(execution, destination),
        "incoming execution context differs from the attested destination"
    );
    Ok(())
}

/// Put a terminal fork's parent conversation on the store the child launches
/// on. The fork resumes the parent's id there, and the child's binding is
/// recorded from that launch, so a parent bound to another account's store
/// would leave the child recorded on a store it never wrote to. A child whose
/// launch cannot be attested as a host one of the parent's agent carries nothing:
/// the launch resolves the same execution and refuses it with its own message.
pub(crate) fn carry_fork_parent(instance: &mut Instance) -> Result<()> {
    let Some((destination, layout)) = fork_parent_destination(instance) else {
        return Ok(());
    };
    let mut binding = [instance.resume_binding.clone()];
    if relocate_known_bindings(&destination, &mut binding, layout)? {
        let [mut resume] = binding;
        if let Some(execution) = resume
            .as_mut()
            .and_then(|binding| binding.execution.as_mut())
        {
            execution.exported_default_store = None;
        }
        instance.resume_binding = resume;
    }
    Ok(())
}

/// [`carry_fork_parent`] for a host child whose parent ran in a sandbox of `source_image`. It can
/// wait on a container, so call it without the session identity lock.
pub(crate) fn copy_sandboxed_fork_parent(
    instance: &mut Instance,
    source_image: &str,
) -> Result<()> {
    let Some((destination, layout)) = fork_parent_destination(instance) else {
        return Ok(());
    };
    let relabel = selinux_relabel(instance);
    let parent = instance.resume_binding.as_mut().expect("a fork parent");
    let execution = parent.execution.as_mut().expect("known execution");
    ensure_relocatable(execution, &destination)?;
    let recorded = &execution.stores[0];
    let source = recorded.canonicalize().unwrap_or_else(|_| recorded.clone());
    let target = destination.stores[0].clone();
    if source == target {
        return Ok(());
    }
    std::fs::create_dir_all(&target).context(ForkCopyRefusal::Failed)?;
    copy_conversation(
        &source,
        &target,
        layout,
        &parent.session_id,
        source_image,
        relabel,
        Existing::ReplaceOlder,
    )?;
    execution.stores[0] = target;
    execution.exported_default_store = None;
    Ok(())
}

/// Where the host launch of a terminal fork reads its known parent, and that agent's layout.
fn fork_parent_destination(
    instance: &Instance,
) -> Option<(ExecutionBinding, TranscriptLayout<'static>)> {
    let parent = instance
        .resume_binding
        .as_ref()
        .filter(|binding| binding.is_known())?
        .execution
        .as_ref()?;
    let layout = transcript_layout(&parent.agent)?;
    match instance.attested_carry_destination() {
        Ok(destination) => (destination.agent == parent.agent).then_some((destination, layout)),
        Err(error) => {
            tracing::debug!(target: "session.store", error = %error, "fork child has no attestable destination; leaving the conversation to the launch checks");
            None
        }
    }
}

/// Why a fork did not get its parent's conversation, in the user's words. It reads as said of a
/// fork that is kept; [`ForkCopyRefusal::not_created`] says it of one that never existed.
#[derive(Debug)]
pub enum ForkCopyRefusal {
    UnsafeId,
    StoreGone,
    Missing,
    NotRegular,
    TooBig,
    NoCompleteLine,
    Helper(&'static str),
    NoHelper(&'static str),
    ColonInPath,
    Failed,
}

impl ForkCopyRefusal {
    fn cause(&self) -> String {
        match self {
            Self::UnsafeId => "the source session's conversation id can't be used as a file name, so it wasn't copied".into(),
            Self::StoreGone => "the source session's conversation folder no longer exists".into(),
            Self::Missing => "the source session's sandbox has no file for this conversation".into(),
            Self::NotRegular => "the source session's conversation file is a link or not a regular file, so it wasn't copied".into(),
            Self::TooBig => "the source session's conversation is over the 2 GiB copy limit".into(),
            Self::NoCompleteLine => "the source session's conversation has no complete line yet".into(),
            Self::Helper(runtime) => format!("{runtime} couldn't read the source session's conversation"),
            Self::NoHelper(runtime) => format!("only the sandbox can read the source session's conversation, and AoE can't do that with {runtime}"),
            Self::ColonInPath => "the source session's folder has ':' in its path, so its conversation can't be read".into(),
            Self::Failed => "the source session's conversation couldn't be copied".into(),
        }
    }

    /// What to do next, for a fork that is kept and for one that was not created.
    fn advice(&self) -> (String, String) {
        let (kept, not_created) = match self {
            Self::StoreGone | Self::Missing => (
                "Delete this fork and fork a session that still has the conversation.",
                "Fork a session that still has the conversation.",
            ),
            Self::UnsafeId
            | Self::NotRegular
            | Self::TooBig
            | Self::NoHelper(_)
            | Self::ColonInPath => (
                "Delete this fork and start a new session.",
                "Start a new session instead.",
            ),
            Self::NoCompleteLine => (
                "The fork is kept, so start it again after the source session replies.",
                "Fork again after the source session replies.",
            ),
            Self::Helper(runtime) => {
                let check =
                    format!("Check that {runtime} is running and has the sandbox image, then");
                return (
                    format!("The fork is kept. {check} start it again."),
                    format!("{check} fork again."),
                );
            }
            Self::Failed => (
                "The fork is kept, so you can start it again.",
                "You can try the fork again.",
            ),
        };
        (kept.into(), not_created.into())
    }

    pub fn not_created(&self) -> String {
        format!(
            "No session was created, because {}. {}",
            self.cause(),
            self.advice().1
        )
    }
}

impl std::fmt::Display for ForkCopyRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "This fork didn't start, because {}. {}",
            self.cause(),
            self.advice().0
        )
    }
}

impl std::error::Error for ForkCopyRefusal {}

/// The native agent whose store a structured fork of the sandboxed `instance` reads or writes,
/// and that store.
pub(crate) fn fork_store(instance: &Instance) -> Option<(&'static AgentDef<'static>, PathBuf)> {
    let profile = instance.effective_profile();
    let agent = crate::session::fork::structured_fork_native_agent(
        &crate::acp::AgentRegistry::with_defaults(),
        &instance.tool,
        instance.agent_name.as_deref(),
        &resolve_config_or_warn(&profile).session,
    )?;
    let home = dirs::home_dir()?;
    let store = config_root(instance, &profile, &instance.tool, agent, &home)?;
    Some((agent, store))
}

const FORK_SOURCE_UNCHECKED: &str = "This fork wasn't created, because AoE couldn't check the source session's sandbox. The Daemon's log says why.";
const FORK_SOURCE_RESETTING: &str = "This fork wasn't created, because the source session's conversation is waiting to be reset. Start the source session once, then fork it again.";
const FORK_SOURCE_UNVERIFIED: &str = "This fork wasn't created, because AoE couldn't verify where the source session's conversation is stored. Start the source session in its sandbox and fork again.";

fn ensure_fork_source_moved(source: &Instance) -> Result<(), &'static str> {
    const NOT_MOVED: &str = "This fork wasn't created, because the source session's sandbox hasn't moved to its own folder yet. Stop the other sandboxed sessions of this agent, stop the Daemon (`aoe serve --stop`, or systemd or launchd if they run it), run `aoe migrate`, start the Daemon again, then fork again.";
    let ready = crate::migrations::v033_isolate_sandbox_content::instance_ready(source)
        .map_err(|error| {
            tracing::warn!(target: "session.store", session = %source.id, error = %format_args!("{error:#}"), "could not check the fork source's store");
            FORK_SOURCE_UNCHECKED
        })?;
    if ready {
        Ok(())
    } else {
        Err(NOT_MOVED)
    }
}

/// Why the sandboxed `source` can't get a sandboxed Terminal view fork that runs `tool` in
/// `path`, or in a `new_folder` such as a worktree, in the user's words.
pub fn terminal_fork_source_refusal(
    source: &Instance,
    tool: &str,
    path: &Path,
    new_folder: bool,
) -> Result<(), &'static str> {
    if source.tool != tool {
        return Err("This fork wasn't created, because a fork of a sandboxed session runs that session's agent, and another one was picked. Pick the source session's agent and fork again.");
    }
    ensure_fork_source_moved(source)?;
    let execution =
        crate::session::fork::named_conversation_execution(source).ok_or(FORK_SOURCE_UNCHECKED)?;
    if crate::migrations::v033_isolate_sandbox_content::terminal_reset_pending(
        source,
        &execution.agent,
    ) {
        return Err(FORK_SOURCE_RESETTING);
    }
    if execution.filesystem != "host" || execution.stores.len() != 1 {
        return Err("This fork wasn't created, because the source session's conversation isn't stored on this machine, so AoE can't copy it. Start a new session instead.");
    }
    if new_folder {
        return Err("This fork wasn't created, because the conversation belongs to the source session's folder, so this fork can't use a worktree or a scratch folder. Turn that off and fork again.");
    }
    if !Instance::paths_match(path, Path::new(&source.project_path), "host") {
        return Err("This fork wasn't created, because the conversation belongs to the source session's folder, and this fork would start in another one. Fork it in the source session's folder.");
    }
    Ok(())
}

/// The sandboxed parent's verified store and conversation, or a create refusal.
pub fn fork_source_origin(source: &Instance) -> Result<super::AcpOrigin, &'static str> {
    use crate::acp::establishment::{AcpEstablishment, EstablishmentTarget};
    let profile = source.effective_profile();
    let agent_name = source.agent_name.as_deref();
    let path = source.repo_config_path();
    if !crate::session::fork::structured_fork_capable_in(&profile, path, &source.tool, agent_name) {
        return Err(crate::session::fork::STRUCTURED_FORK_NEEDS_FORKING_AGENT);
    }
    if let Some(reason) =
        crate::session::fork::sandbox_fork_refusal_in(&profile, path, &source.tool, agent_name)
    {
        return Err(reason);
    }
    ensure_fork_source_moved(source)?;
    let agent = crate::session::fork::structured_fork_native_agent(
        &crate::acp::AgentRegistry::with_defaults(),
        &source.tool,
        agent_name,
        &resolve_config_or_warn(&profile).session,
    )
    .ok_or(FORK_SOURCE_UNCHECKED)?;
    if crate::migrations::v033_isolate_sandbox_content::structured_reset_pending(source, agent.name)
    {
        return Err(FORK_SOURCE_RESETTING);
    }
    let sid = source
        .acp_session_id
        .as_deref()
        .ok_or(FORK_SOURCE_UNVERIFIED)?;
    let Some(AcpEstablishment::Applied { attempt_id }) = &source.acp_establishment else {
        return Err(FORK_SOURCE_UNVERIFIED);
    };
    let has_selection = matches!(
        source.selected_acp_target(),
        Ok(EstablishmentTarget::Load { session_id, import: false }) if session_id == sid
    );
    if !source.is_structured()
        || !source.is_sandboxed()
        || !has_selection
        || source.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
    {
        return Err(FORK_SOURCE_UNVERIFIED);
    }
    let origin = source.acp_origin_of(sid).ok_or(FORK_SOURCE_UNVERIFIED)?;
    let proof = origin
        .sandbox_store
        .as_ref()
        .ok_or(FORK_SOURCE_UNVERIFIED)?;
    let store = origin.store.as_deref().ok_or(FORK_SOURCE_UNVERIFIED)?;
    let (store_root, transcript_root) = origin
        .attested_sandbox_roots(agent.name, store)
        .ok_or(FORK_SOURCE_UNVERIFIED)?;
    if proof.source_id != source.id
        || proof.attempt_id != *attempt_id
        || !store_root.is_at(store)
        || !transcript_root.is_at(transcript_root.path())
    {
        return Err(FORK_SOURCE_UNVERIFIED);
    }
    Ok(origin.clone())
}

/// Put the newest file the agent keeps for `session_id` in `source_store` at the same path in
/// the sandboxed fork `child`'s store, up to its last complete line.
pub fn copy_fork_conversation(
    source_store: &Path,
    child: &Instance,
    session_id: &str,
) -> Result<()> {
    let (layout, child_store, image) = (|| -> Result<_> {
        let (agent, store) = fork_store(child).context("the fork has no sandbox store")?;
        let layout = agent
            .native_store
            .and_then(AgentStoreDeclaration::transcript_layout)
            .context("the fork's agent names no conversation file")?;
        let sandbox = child
            .sandbox_info
            .as_ref()
            .context("the fork has no sandbox")?;
        Ok((layout, store, &sandbox.image))
    })()
    .context(ForkCopyRefusal::Failed)?;
    copy_conversation(
        source_store,
        &child_store,
        layout,
        session_id,
        image,
        selinux_relabel(child),
        Existing::Keep,
    )
}

/// What a copy does with a file its destination already has for the conversation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Existing {
    Keep,
    /// For a store that outlives the fork, where an earlier fork left its copy.
    ReplaceOlder,
}

/// Put the newest file `layout` names for `session_id` in `source_store` at the same path in
/// `target_store`, up to its last complete line. A source AoE is denied is read by a container
/// of `helper_image`.
pub(crate) fn copy_conversation(
    source_store: &Path,
    target_store: &Path,
    layout: TranscriptLayout,
    session_id: &str,
    helper_image: &str,
    relabel: bool,
    existing: Existing,
) -> Result<()> {
    try_copy_conversation(
        source_store,
        target_store,
        layout,
        session_id,
        helper_image,
        relabel,
        existing,
    )
    .map_err(|error| {
        if error.is::<ForkCopyRefusal>() {
            error
        } else {
            error.context(ForkCopyRefusal::Failed)
        }
    })
}

pub(crate) fn selinux_relabel(instance: &Instance) -> bool {
    resolve_config_or_warn(&instance.effective_profile())
        .sandbox
        .selinux_relabel
}

fn try_copy_conversation(
    source_store: &Path,
    target_store: &Path,
    layout: TranscriptLayout,
    session_id: &str,
    helper_image: &str,
    relabel: bool,
    existing: Existing,
) -> Result<()> {
    // The id names a file, and an ACP id can be any string.
    anyhow::ensure!(is_valid_session_id(session_id), ForkCopyRefusal::UnsafeId);
    let target = AnchoredDir::open(target_store)?;
    if existing == Existing::Keep {
        let (kept, _) = transcripts_by_id(layout, &target, session_id)?;
        // A lookup that can't tell is left to the publish below, which then never replaces.
        if !regular_transcripts(kept).0.is_empty() {
            return Ok(());
        }
    }

    let SourceFile {
        relative,
        file,
        len,
        modified,
    } = match read_directly(source_store, layout, session_id) {
        Err(error) if is_errno(&error, &[Errno::EACCES, Errno::EPERM]) => read_through_helper(
            source_store,
            helper_image,
            relabel,
            target_store,
            layout,
            session_id,
        )?,
        read => read?,
    };
    anyhow::ensure!(len <= TRANSCRIPT_MAX_BYTES as u64, ForkCopyRefusal::TooBig);
    let mut lines = complete_lines(file, len)?;
    let published = match existing {
        Existing::Keep => {
            if let Some(folder) = relative.parent() {
                target.ensure_dir(folder)?;
            }
            target.publish_file(
                &relative,
                &mut std::io::BufReader::with_capacity(1 << 20, &mut lines),
                std::fs::Permissions::from_mode(0o600),
                false,
                None,
            )?
        }
        Existing::ReplaceOlder => {
            let time = CopyTime::Source {
                len: lines.0.limit(),
            };
            publish_newer(&target, &relative, &mut lines, Some(modified), time)?
        }
    };
    anyhow::ensure!(published, "the fork's store already has {relative:?}");
    Ok(())
}

fn is_errno(error: &anyhow::Error, any: &[Errno]) -> bool {
    error
        .downcast_ref::<Errno>()
        .is_some_and(|errno| any.contains(errno))
}

/// A conversation file as it was when opened.
struct SourceFile {
    /// Its path in the store.
    relative: PathBuf,
    file: File,
    len: u64,
    modified: std::time::SystemTime,
}

/// The newest regular file `layout` names for `session_id` in `store`. No link below `store` is
/// followed.
fn read_directly(store: &Path, layout: TranscriptLayout, session_id: &str) -> Result<SourceFile> {
    let root = match AnchoredDir::open(store) {
        Err(error) if is_errno(&error, &[Errno::ENOENT]) => {
            return Err(error.context(ForkCopyRefusal::StoreGone))
        }
        root => root?,
    };
    let (found, _) = transcripts_by_id(layout, &root, session_id)?;
    let mut newest: Option<(std::time::SystemTime, PathBuf, File)> = None;
    let mut irregular = false;
    for (relative, lookup) in found {
        match lookup {
            Ok(Some(true)) => {
                let Some(file) = root.open_regular(&relative, usize::MAX)? else {
                    continue;
                };
                let modified = file.metadata()?.modified()?;
                if newest.as_ref().is_none_or(|(at, ..)| modified > *at) {
                    newest = Some((modified, relative, file));
                }
            }
            Ok(Some(false)) => irregular = true,
            Ok(None) => {}
            Err(error) if missing_or_hostile(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let Some((modified, relative, file)) = newest else {
        anyhow::bail!(if irregular {
            ForkCopyRefusal::NotRegular
        } else {
            ForkCopyRefusal::Missing
        });
    };
    let len = file.metadata()?.len();
    Ok(SourceFile {
        relative,
        file,
        len,
        modified,
    })
}

/// [`read_directly`] for a store AoE is denied: a one-shot container finds and reads the file
/// as root, into an unnamed file beside the copy's destination.
fn read_through_helper(
    store: &Path,
    image: &str,
    relabel: bool,
    target_store: &Path,
    layout: TranscriptLayout,
    session_id: &str,
) -> Result<SourceFile> {
    let runtime = crate::containers::get_container_runtime();
    let runtime_name = runtime.display_name();
    anyhow::ensure!(
        crate::session::sandbox_login::helper::supports_runtime(runtime.kind),
        ForkCopyRefusal::NoHelper(runtime_name)
    );
    anyhow::ensure!(
        !store.as_os_str().as_bytes().contains(&b':'),
        ForkCopyRefusal::ColonInPath
    );
    anyhow::ensure!(!image.starts_with('-'), "invalid sandbox image {image:?}");
    let relabel = relabel && runtime.base.supports_selinux_relabel;
    let mut mount = store.as_os_str().to_os_string();
    mount.push(format!(
        ":{HELPER_MOUNT}:ro{}",
        if relabel { ",z" } else { "" }
    ));
    let folder = Path::new(layout.directory);
    let leaf = transcript_name(layout, session_id)?;
    let name = format!("aoe-fork-copy-{}", uuid::Uuid::new_v4().simple());

    let mut content = tempfile::tempfile_in(target_store)?;
    let mut report = tempfile::tempfile()?;
    let mut helper = runtime
        .base
        .command()
        .args(["run", "--rm", "--name", &name, "--network", "none"])
        // The conversation goes to stdout, and a log could outlive the container.
        .args(["--log-driver", "none"])
        .args(["--user", "0", "--pull", "never", "--entrypoint", "sh", "-v"])
        .arg(mount)
        .arg(image)
        .args(["-c", HELPER_SCRIPT, "sh", HELPER_MOUNT])
        .arg(folder)
        .arg(&leaf)
        .arg(TRANSCRIPT_MAX_BYTES.to_string())
        .stdin(Stdio::null())
        .stdout(content.try_clone()?)
        .stderr(report.try_clone()?)
        .spawn()
        .context(ForkCopyRefusal::Helper(runtime_name))?;
    let Some(status) = crate::process::wait_with_timeout(&mut helper, HELPER_TIMEOUT)? else {
        // Killing the client leaves the container running.
        if let Err(error) = runtime.remove(&name, true) {
            tracing::warn!(target: "session.store", %name, %error, "could not remove the fork helper");
        }
        return Err(anyhow::anyhow!("the fork helper timed out")
            .context(ForkCopyRefusal::Helper(runtime_name)));
    };

    let mut stderr = Vec::new();
    report.rewind()?;
    report.take(64 * 1024).read_to_end(&mut stderr)?;
    match status.code() {
        Some(0) => {}
        Some(10) => anyhow::bail!(ForkCopyRefusal::Missing),
        Some(11) => anyhow::bail!(ForkCopyRefusal::NotRegular),
        Some(12) => anyhow::bail!(ForkCopyRefusal::TooBig),
        _ => {
            return Err(anyhow::anyhow!(
                "the fork helper ended with {status}: {}",
                String::from_utf8_lossy(&stderr)
            )
            .context(ForkCopyRefusal::Helper(runtime_name)))
        }
    }
    // The source's sandbox names the folder, so only a path the layout names is used.
    let mut reported = stderr.split(|byte| *byte == 0).skip(1);
    let relative = reported
        .next()
        .map(|reported| Path::new(OsStr::from_bytes(reported)))
        .filter(|path| {
            path.components()
                .all(|part| matches!(part, Component::Normal(_)))
                && path.file_name() == Some(OsStr::new(&leaf))
                && path.parent().and_then(Path::parent) == Some(folder)
        })
        .context("the fork helper reported no path the layout names")?
        .to_path_buf();
    // The size before the read, so a file cut during it is refused like a direct read's.
    let mut number = || -> Result<u64> {
        Ok(std::str::from_utf8(reported.next().unwrap_or_default())?.parse()?)
    };
    let len = number()?;
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(number()?);
    content.rewind()?;
    Ok(SourceFile {
        relative,
        file: content,
        len,
        modified,
    })
}

/// A proof-capable helper uses openat/O_NOFOLLOW, not the general carry's bytes-only shell
/// protocol. Python is optional: an image without it cannot attest a protected source.
const PROOF_HELPER_SCRIPT: &str = r#"
import os, sys, stat, json
root, prefix, leaf, maximum, purpose = sys.argv[1:]
maximum = int(maximum)
if purpose not in ('snapshot', 'isolation'): raise RuntimeError('invalid proof purpose')
flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
store = os.open(root, flags)
base = os.dup(store)
parts = list(filter(None, prefix.split('/')))
for i, part in enumerate(parts):
    if part in ('.', '..'): raise RuntimeError('unsafe layout')
    selected = os.O_RDONLY | os.O_DIRECTORY
    if i != len(parts) - 1: selected |= os.O_NOFOLLOW
    nxt = os.open(part, selected, dir_fd=base)
    os.close(base)
    base = nxt

def stamp(fd):
    s = os.fstat(fd)
    return (s.st_dev, s.st_ino, s.st_size, s.st_mtime_ns, s.st_ctime_ns)

def scan():
    before = stamp(base)
    names = sorted(os.listdir(base))
    if len(names) >= 4096: raise RuntimeError('incomplete scan')
    directories, found = [], []
    for name in names:
        s = os.stat(name, dir_fd=base, follow_symlinks=False)
        if stat.S_ISLNK(s.st_mode): raise RuntimeError('linked project')
        if not stat.S_ISDIR(s.st_mode): continue
        d = os.open(name, flags, dir_fd=base)
        try:
            ds = stamp(d)
            directories.append((name, ds))
            if purpose == 'isolation':
                try: fs = os.stat(leaf, dir_fd=d, follow_symlinks=False)
                except FileNotFoundError: continue
                if not stat.S_ISREG(fs.st_mode): raise RuntimeError('nonregular transcript')
                identity = (fs.st_dev, fs.st_ino)
                found.append((fs.st_mtime_ns, name, None, identity, ds))
                continue
            try: f = os.open(leaf, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=d)
            except FileNotFoundError: continue
            fs = os.fstat(f)
            if not stat.S_ISREG(fs.st_mode):
                os.close(f)
                raise RuntimeError('nonregular transcript')
            found.append((fs.st_mtime_ns, name, f, stamp(f), ds))
        finally: os.close(d)
    if before != stamp(base) or names != sorted(os.listdir(base)):
        raise RuntimeError('changing source directory')
    return before, directories, found

before, directories, found = scan()
snapshot = None
if purpose == 'snapshot':
    if not found: raise RuntimeError('missing transcript')
    found.sort(key=lambda x: (x[0], x[1]))
    _, name, fd, original, directory = found[-1]
    for candidate in found[:-1]: os.close(candidate[2])
    if original[2] > maximum: raise RuntimeError('oversized transcript')
    remaining = original[2]
    while remaining:
        data = os.read(fd, min(65536, remaining))
        if not data: raise RuntimeError('truncated transcript')
        sys.stdout.buffer.write(data)
        remaining -= len(data)
    sys.stdout.buffer.flush()
    if stamp(fd) != original: raise RuntimeError('changing source file')
    snapshot = {'relative': name + '/' + leaf, 'length': original[2]}
after, current, extra = scan()
files = sorted(candidate[3][:2] for candidate in found)
if before != after or directories != current or files != sorted(candidate[3][:2] for candidate in extra):
    raise RuntimeError('changing source directory')
if purpose == 'snapshot':
    for candidate in extra: os.close(candidate[2])
    d = os.open(name, flags, dir_fd=base)
    s = os.stat(leaf, dir_fd=d, follow_symlinks=False)
    if stamp(d) != directory or (s.st_dev, s.st_ino) != original[:2] or stamp(fd) != original:
        raise RuntimeError('replaced source file')
    os.close(d)
    os.close(fd)
sys.stderr.write(json.dumps({'store': stamp(store)[:2], 'root': stamp(base)[:2],
    'directories': [(name, ds[:2]) for name, ds in directories],
    'files': files, 'snapshot': snapshot}))
"#;

#[cfg(all(test, target_os = "linux"))]
pub(crate) use tests::install_proof_runtime;

#[derive(serde::Deserialize)]
struct HelperSnapshot {
    relative: PathBuf,
    length: u64,
}

#[derive(serde::Deserialize)]
struct HelperProof {
    store: (u64, u64),
    root: (u64, u64),
    directories: Vec<(PathBuf, (u64, u64))>,
    files: Vec<(u64, u64)>,
    snapshot: Option<HelperSnapshot>,
}

pub(crate) struct ProvenHelperIsolation {
    pub(crate) store: crate::session::capture::store::DirId,
    pub(crate) root: crate::session::capture::store::DirId,
    pub(crate) directories: Vec<(u64, u64)>,
    pub(crate) files: Vec<(u64, u64)>,
}

pub(crate) struct ProvenHelperSource {
    pub(crate) isolation: ProvenHelperIsolation,
    pub(crate) relative: PathBuf,
    pub(crate) file: File,
    pub(crate) length: u64,
}

fn accept_helper_report(
    report: &[u8],
    store: &AnchoredDir,
    root: &AnchoredDir,
) -> Result<(ProvenHelperIsolation, Option<HelperSnapshot>)> {
    let proof: HelperProof = serde_json::from_slice(report)
        .context("the source helper supplied no supported directory proof")?;
    anyhow::ensure!(
        proof.directories.len() < 4096
            && proof.files.len() <= proof.directories.len()
            && proof.files.iter().all(|(_, ino)| *ino != 0),
        "incomplete helper project scan"
    );
    let mut directories = Vec::with_capacity(proof.directories.len());
    for (relative, identity) in proof.directories {
        anyhow::ensure!(
            relative.components().count() == 1
                && matches!(relative.components().next(), Some(Component::Normal(_)))
                && identity.1 != 0,
            "invalid helper project identity"
        );
        directories.push(identity);
    }
    // Comparable retained roots bind the helper's no-follow scan. Reopening its children
    // here would require the very host permissions the privileged helper replaces.
    let isolation = ProvenHelperIsolation {
        store: crate::session::capture::store::DirId::from_helper(
            store,
            proof.store.0,
            proof.store.1,
        )?,
        root: crate::session::capture::store::DirId::from_helper(root, proof.root.0, proof.root.1)?,
        directories,
        files: proof.files,
    };
    Ok((isolation, proof.snapshot))
}

fn accept_helper_proof(
    report: &[u8],
    mut file: File,
    store: &AnchoredDir,
    root: &AnchoredDir,
    leaf: &str,
) -> Result<ProvenHelperSource> {
    let (isolation, snapshot) = accept_helper_report(report, store, root)?;
    let snapshot = snapshot.context("source helper supplied no snapshot")?;
    anyhow::ensure!(
        !isolation.files.is_empty()
            && snapshot.relative.components().count() == 2
            && snapshot
                .relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            && snapshot.relative.as_os_str()
                == snapshot
                    .relative
                    .components()
                    .collect::<PathBuf>()
                    .as_os_str()
            && snapshot.relative.file_name() == Some(OsStr::new(leaf))
            && snapshot.length <= TRANSCRIPT_MAX_BYTES as u64
            && file.metadata()?.len() == snapshot.length,
        "invalid source helper snapshot"
    );
    file.rewind()?;
    Ok(ProvenHelperSource {
        isolation,
        relative: snapshot.relative,
        file,
        length: snapshot.length,
    })
}

/// Attest isolation without requiring the source transcript still to exist.
pub(crate) fn inspect_proven_through_helper(
    store: &Path,
    image: &str,
    layout: TranscriptLayout,
    session_id: &str,
) -> Result<ProvenHelperIsolation> {
    let host = AnchoredDir::open_traversal(&store.canonicalize()?)?;
    let root = host.child_reference(Path::new(layout.directory))?;
    let report = run_proof_helper(store, image, layout, session_id, None)?;
    let (isolation, snapshot) = accept_helper_report(&report, &host, &root)?;
    anyhow::ensure!(snapshot.is_none(), "isolation helper returned a snapshot");
    Ok(isolation)
}

/// Only an attested, stable helper snapshot can mint a fork receipt. Host/helper directory
/// identities must be exactly comparable, including across container mount namespaces.
pub(crate) fn read_proven_through_helper(
    store: &Path,
    image: &str,
    layout: TranscriptLayout,
    session_id: &str,
) -> Result<ProvenHelperSource> {
    let host = AnchoredDir::open_traversal(&store.canonicalize()?)?;
    let root = host.child_reference(Path::new(layout.directory))?;
    let content = tempfile::tempfile()?;
    let report = run_proof_helper(store, image, layout, session_id, Some(&content))?;
    accept_helper_proof(
        &report,
        content,
        &host,
        &root,
        &transcript_name(layout, session_id)?,
    )
}

fn run_proof_helper(
    store: &Path,
    image: &str,
    layout: TranscriptLayout,
    session_id: &str,
    snapshot: Option<&File>,
) -> Result<Vec<u8>> {
    let runtime = crate::containers::get_container_runtime();
    anyhow::ensure!(
        crate::session::sandbox_login::helper::supports_runtime(runtime.kind)
            && !store.as_os_str().as_bytes().contains(&b':')
            && !image.starts_with('-'),
        "the source helper cannot attest this runtime or mount"
    );
    let mut mount = store.as_os_str().to_os_string();
    // Even relabeling changes source metadata. A proof helper never requests :z/:Z;
    // an existing label that prevents reading is an unprovable-source refusal.
    mount.push(format!(":{HELPER_MOUNT}:ro"));
    let name = format!("aoe-fork-proof-{}", uuid::Uuid::new_v4().simple());
    let mut report = tempfile::tempfile()?;
    let leaf = transcript_name(layout, session_id)?;
    let stdout = match snapshot {
        Some(file) => Stdio::from(file.try_clone()?),
        None => Stdio::null(),
    };
    let mut helper = runtime
        .base
        .command()
        .args([
            "run",
            "--rm",
            "--name",
            &name,
            "--network",
            "none",
            "--log-driver",
            "none",
        ])
        .args([
            "--user",
            "0",
            "--pull",
            "never",
            "--entrypoint",
            "python3",
            "-v",
        ])
        .arg(mount)
        .arg(image)
        .args([
            "-c",
            PROOF_HELPER_SCRIPT,
            HELPER_MOUNT,
            layout.directory,
            &leaf,
        ])
        .arg(TRANSCRIPT_MAX_BYTES.to_string())
        .arg(if snapshot.is_some() {
            "snapshot"
        } else {
            "isolation"
        })
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(report.try_clone()?)
        .spawn()
        .context("the source helper's optional proof capability is unavailable")?;
    let status = crate::process::wait_with_timeout(&mut helper, HELPER_TIMEOUT)?;
    if status.is_none() {
        _ = runtime.remove(&name, true);
    }
    anyhow::ensure!(
        status.is_some_and(|s| s.success()),
        "the source helper could not attest its snapshot"
    );
    report.rewind()?;
    let mut proof = Vec::new();
    report.take(1024 * 1024 + 1).read_to_end(&mut proof)?;
    anyhow::ensure!(proof.len() <= 1024 * 1024, "oversized source helper proof");
    Ok(proof)
}

/// Fails when the file ends before the limit, so a file cut mid-copy is never published.
pub(crate) struct WholeTake(std::io::Take<File>);

impl Read for WholeTake {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.0.read(buffer)?;
        if read == 0 && !buffer.is_empty() && self.0.limit() > 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(read)
    }
}

/// `file` up to and including the last newline within its first `len` bytes.
pub(crate) fn complete_lines(file: File, len: u64) -> Result<WholeTake> {
    let mut buffer = vec![0; 64 * 1024];
    let mut end = len;
    while end > 0 {
        let start = end.saturating_sub(buffer.len() as u64);
        let chunk = &mut buffer[..(end - start) as usize];
        file.read_exact_at(chunk, start)?;
        if let Some(newline) = chunk.iter().rposition(|byte| *byte == b'\n') {
            return Ok(WholeTake(file.take(start + newline as u64 + 1)));
        }
        end = start;
    }
    anyhow::bail!(ForkCopyRefusal::NoCompleteLine)
}

/// The ids whose transcripts a carry copies: the terminal conversation, the
/// structured one, or both when the row holds each.
pub fn conversation_ids(instance: &Instance) -> Vec<String> {
    let mut ids: Vec<String> = [
        instance.agent_session_id.as_deref(),
        instance.acp_session_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|id| is_valid_session_id(id))
    .map(str::to_string)
    .collect();
    ids.dedup();
    ids
}

/// The agent config root one tool reads on this session: the per-instance
/// sandbox store when the session is sandboxed, else what [`host_store`]
/// resolves, so the carry writes where the launch-time transcript probe reads.
///
/// `profile` is explicit rather than the instance's own because a restart that
/// also moves profiles resolves the incoming tool under the target profile's
/// config.
fn config_root(
    instance: &Instance,
    profile: &str,
    tool: &str,
    agent: &'static AgentDef<'static>,
    home: &Path,
) -> Option<PathBuf> {
    let declared = resolve_config_or_warn(profile)
        .session
        .agent_config_dir_for(tool, home);
    if instance.is_sandboxed() {
        return container_config::sandbox_store_dir(
            agent.name,
            home,
            declared.as_deref(),
            &instance.id,
        )
        .ok()
        .flatten();
    }
    host_store(
        agent.name,
        declared.as_deref(),
        &instance.resolved_host_environment(),
    )
    .ok()
}

/// The config root `tool` reads for this host session, which identifies the account behind it.
/// `None` for a sandboxed row (its store is per container), an unresolvable root, or an agent
/// that declares no transcript layout.
pub fn host_account_root(instance: &Instance, profile: &str, tool: &str) -> Option<PathBuf> {
    if instance.is_sandboxed() {
        return None;
    }
    let agent = carry_agent(profile, tool, &instance.detect_as)?;
    transcript_layout(agent.name)?;
    config_root(instance, profile, tool, agent, &dirs::home_dir()?)
}

/// The directory `[session.agent_config_dir]` declares for `tool` under `profile`, if any.
/// Unlike [`host_account_root`] it never falls back to the environment or the agent's default.
pub fn declared_account_dir(profile: &str, tool: &str) -> Option<PathBuf> {
    resolve_config_or_warn(profile)
        .session
        .agent_config_dir_for(tool, &dirs::home_dir()?)
}

/// The account tool the worker runs as: [`launched_account`], else the row's tool.
pub fn running_account(instance: &Instance) -> &str {
    launched_account(instance).unwrap_or(&instance.tool)
}

/// The other account of the same agent that `instance.agent_name` launches the worker as, when it
/// names one. A swap left this behind before it cleared `agent_name`: the row says one account
/// while its worker, and so its newest transcript, belong to the other.
pub fn launched_account(instance: &Instance) -> Option<&str> {
    let name = instance
        .agent_name
        .as_deref()
        .filter(|name| *name != instance.tool)?;
    let profile = instance.effective_profile();
    if instance.is_sandboxed()
        || declared_account_dir(&profile, name).is_none()
        || !is_account_swap(
            &instance.source_profile,
            &instance.tool,
            &instance.detect_as,
            &instance.source_profile,
            name,
        )
    {
        return None;
    }
    let native = carry_agent(&instance.source_profile, name, "")?.name;
    let key = crate::acp::supervisor::declared_config_key(
        &resolve_config_or_warn(&profile).session,
        &instance.tool,
        name,
        native,
    );
    (key == name).then_some(name)
}

/// Copy `relative` from `source` to `target`.
///
/// A destination copy at least as new as the source is left alone; a strictly
/// older one is replaced. The source account is the one the session was just
/// running on, so its transcript is the live continuation, and an older
/// destination is a stale earlier carry. Skipping it unconditionally forked the
/// conversation on a swap back: `A -> B -> A` found `A`'s pre-swap copy still
/// in place and resumed that, silently stranding everything that happened on
/// `B` under `B`'s root.
///
/// The content lands under a staging name before it is published, so a half
/// transcript is never reachable under the real one: it would resume into a
/// conversation that silently loses its tail. A crash leaves the staging name
/// behind instead, which nothing reads.
/// Copy one transcript and report whether the conversation is readable at the
/// destination afterward. `true` covers a skipped newer destination copy too:
/// the file there is a regular transcript this carry found live, which is what
/// a resume reads. `false` is every silent skip (`copy_file` has several:
/// missing or oversized source, a staging name left in place, a publish that
/// lost the no-replace race) — those must not authorize a known binding's
/// relocation to a store the launch would then trust.
fn copy_file_confirmed(
    source: &AnchoredDir,
    target: &AnchoredDir,
    relative: &Path,
) -> Result<bool> {
    let Some(mut reader) = source.open_regular(relative, TRANSCRIPT_MAX_BYTES)? else {
        if source.regular_exists(relative) {
            tracing::warn!(
                target: "session.store",
                transcript = %relative.display(),
                max_bytes = TRANSCRIPT_MAX_BYTES,
                "transcript is larger than the carry cap and was not copied"
            );
        }
        return Ok(false);
    };
    let incoming = source.regular_modified(relative)?;
    publish_newer(target, relative, &mut reader, incoming, CopyTime::Now)
}

/// The modification time a copy gets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyTime {
    Now,
    /// The source's, read before the copy, so a source written during it still counts as newer.
    /// `len` is the copy's length.
    Source {
        len: u64,
    },
}

/// Whether a copy of `len` bytes modified at `modified` is newer than the `existing` one.
/// The helper reports whole seconds, and conversations only grow, so a tie goes to the longer.
fn is_newer_copy(modified: SystemTime, len: u64, existing: SystemTime, existing_len: u64) -> bool {
    let since_epoch = |time: SystemTime| {
        time.duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
    };
    let (modified, existing) = (since_epoch(modified), since_epoch(existing));
    let order = if modified.subsec_nanos() == 0 || existing.subsec_nanos() == 0 {
        modified.as_secs().cmp(&existing.as_secs())
    } else {
        modified.cmp(&existing)
    };
    order.then(len.cmp(&existing_len)).is_gt()
}

/// The lock for one conversation in one store, whose copies share a staging name.
fn publishing_lock(target: &AnchoredDir, relative: &Path) -> Result<Arc<Mutex<()>>> {
    type Key = ((nix::libc::dev_t, nix::libc::ino_t), PathBuf);
    static LOCKS: LazyLock<Mutex<HashMap<Key, Arc<Mutex<()>>>>> = LazyLock::new(Mutex::default);
    let key = (target.identity()?, relative.to_path_buf());
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    Ok(locks.entry(key).or_default().clone())
}

/// Publish `reader` as `relative` unless `target` has a copy that `incoming` doesn't show to be
/// older, and report whether a readable conversation is there afterward.
fn publish_newer(
    target: &AnchoredDir,
    relative: &Path,
    reader: &mut impl Read,
    incoming: Option<std::time::SystemTime>,
    time: CopyTime,
) -> Result<bool> {
    let publishing = publishing_lock(target, relative)?;
    let _publishing = publishing.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(parent) = relative.parent() {
        target.ensure_dir(parent)?;
    }
    let existing = match target.open_regular(relative, usize::MAX)? {
        Some(file) => {
            let metadata = file.metadata()?;
            Some((metadata.modified()?, metadata.len()))
        }
        None => None,
    };
    let replace = match (existing, incoming) {
        // Nothing there, or nothing readable there: publish without replacing,
        // so a writer that lands one first keeps it.
        (None, _) => None,
        (Some((existing, existing_len)), Some(incoming))
            if match time {
                CopyTime::Now => incoming > existing,
                CopyTime::Source { len } => is_newer_copy(incoming, len, existing, existing_len),
            } =>
        {
            Some(existing)
        }
        // Current, or two timestamps that cannot be ordered. Either way the
        // destination is not provably stale, so leave it.
        (Some(_), _) => return Ok(target.regular_exists(relative)),
    };
    let staging = staging_path(relative);
    // A leftover from a crashed carry: the publish below would hand over
    // whatever it holds, so start from a fresh file.
    target.remove_file(&staging)?;
    let Some(mut writer) = target.create_new_regular(&staging)? else {
        return Ok(false);
    };
    let copied = std::io::copy(reader, &mut writer)
        .and_then(|_| match (time, incoming) {
            (CopyTime::Source { .. }, Some(incoming)) => writer.set_modified(incoming),
            _ => Ok(()),
        })
        .and_then(|()| writer.sync_all())
        .map_err(anyhow::Error::from)
        .and_then(|()| target.publish_staged(&staging, relative, replace));
    match copied {
        Ok(true) => Ok(true),
        // A replace that lost to a concurrent writer left a newer live copy.
        Ok(false) if replace.is_some() => Ok(target.regular_exists(relative)),
        Ok(false) => Ok(false),
        Err(error) => {
            _ = target.remove_file(&staging);
            Err(error)
        }
    }
}

/// The temporary name `relative` is written under before it is published.
/// Same directory, so the rename is atomic.
fn staging_path(relative: &Path) -> PathBuf {
    let mut staged = relative.as_os_str().to_os_string();
    staged.push(".aoe-carry");
    PathBuf::from(staged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::capture::store::DirId;

    fn seed_transcript(root: &Path, encoded: &str, session_id: &str, body: &str) -> PathBuf {
        let dir = root.join("projects").join(encoded);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{session_id}.jsonl"));
        std::fs::write(&path, body).unwrap();
        path
    }

    fn carry(source: &Path, target: &Path, session_ids: &[&str]) -> ConversationCarry {
        ConversationCarry {
            agent: "claude",
            layout: transcript_layout("claude").unwrap(),
            source_root: source.to_path_buf(),
            target_root: target.to_path_buf(),
            session_ids: session_ids.iter().map(|id| id.to_string()).collect(),
            required: false,
            reserved_only: false,
        }
    }

    #[test]
    fn is_account_swap_only_for_two_names_of_one_agent() {
        const PROFILE: &str = "account-swap-classify-test";
        let _registry = crate::session::install_aliases(
            PROFILE,
            &[
                ("claude-1", "claude"),
                ("claude-2", "claude"),
                ("cx", "codex"),
            ],
        );

        // (current tool, stored alias, new tool, is an account swap)
        let cases = [
            ("claude-1", "claude", "claude-2", true),
            // A built-in reached under its own name is still the same account.
            ("claude", "", "claude-2", true),
            ("claude-2", "claude", "claude", true),
            // A different agent: carrying a transcript there is meaningless.
            ("claude-1", "claude", "cx", false),
            ("claude-1", "claude", "codex", false),
            // No swap at all.
            ("claude-1", "claude", "claude-1", false),
            // Nothing resolves the tool, so nothing proves the agent matches.
            ("claude-1", "claude", "mystery", false),
        ];
        for (tool, detect_as, new_tool, expected) in cases {
            assert_eq!(
                is_account_swap(PROFILE, tool, detect_as, PROFILE, new_tool),
                expected,
                "{tool} -> {new_tool}"
            );
        }
    }

    /// The decisive end-to-end fact: a host session pinned to two accounts
    /// through `agent_config_dir` must have its transcript copied into the
    /// directory the launch-time resume probe reads. If those two disagree the
    /// launch downgrades `--resume <sid>` to `--session-id <sid>`, which the
    /// agent rejects as already in use now that the transcript exists there.
    #[test]
    #[serial_test::serial]
    fn carry_lands_where_the_launch_probe_looks_for_it() {
        const SID: &str = "11111111-2222-3333-4444-555555555555";
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let home = dirs::home_dir().expect("home");
        let app_dir = crate::session::get_app_dir().expect("app dir");
        std::fs::create_dir_all(&app_dir).expect("app dir");
        std::fs::write(
            app_dir.join("config.toml"),
            "[session.agent_detect_as]\n\
             claude-1 = \"claude\"\n\
             claude-2 = \"claude\"\n\
             \n\
             [session.agent_config_dir]\n\
             claude-1 = \"~/dot-claude-1\"\n\
             claude-2 = \"~/dot-claude-2\"\n",
        )
        .expect("config");
        let profile = crate::session::config::effective_profile("");
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
        crate::session::config::profile_config::resolve_config_or_warn(&profile);

        let project = home.join("project");
        std::fs::create_dir_all(&project).expect("project");
        let mut inst = Instance::new("t", project.to_str().unwrap());
        inst.tool = "claude-1".to_string();
        inst.detect_as = "claude".to_string();
        inst.agent_session_id = Some(SID.to_string());

        let swap = classify(&inst, &profile, "claude-2");
        let ToolSwap::KeepConversation(Some(carry)) = swap else {
            panic!("an account swap with a conversation must plan a carry, got {swap:?}");
        };
        assert_eq!(carry.source_root, home.join("dot-claude-1"));
        assert_eq!(carry.target_root, home.join("dot-claude-2"));

        // Seed the outgoing account exactly where Claude writes it, then carry.
        let encoded = crate::session::capture::encode_claude_project_path(
            &crate::session::capture::canonicalize_or_raw(project.to_str().unwrap())
                .to_string_lossy(),
        );
        let seeded = carry.source_root.join("projects").join(&encoded);
        std::fs::create_dir_all(&seeded).expect("seed dir");
        std::fs::write(seeded.join(format!("{SID}.jsonl")), "conversation\n").expect("seed");

        assert!(
            crate::session::capture::claude_host_transcript_confirmed_absent(
                project.to_str().unwrap(),
                SID,
                &[],
                inst.declared_agent_config_dir_for("claude-2").as_deref(),
            ),
            "pre-condition: the incoming account cannot see it yet"
        );

        carry.run();

        assert!(
            !crate::session::capture::claude_host_transcript_confirmed_absent(
                project.to_str().unwrap(),
                SID,
                &[],
                inst.declared_agent_config_dir_for("claude-2").as_deref(),
            ),
            "after the carry the launch must resume rather than re-pin the id"
        );
    }

    /// Set `path`'s mtime so the newer-wins comparison is deterministic rather
    /// than at the mercy of filesystem timestamp granularity.
    fn set_age(path: &Path, seconds_ago: u64) {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds_ago);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    /// Newer wins: a fresher destination is kept, and a swap back to an account
    /// holding a pre-swap snapshot resumes the work done on the other account.
    #[test]
    fn run_keeps_the_newer_copy_in_either_direction() {
        let temp = tempfile::tempdir().unwrap();
        let account_a = temp.path().join("claude-1");
        let account_b = temp.path().join("claude-2");
        let on_a = seed_transcript(&account_a, "-work-repo", "sid-a", "first\n");
        let on_b = seed_transcript(&account_b, "-work-repo", "sid-a", "already here\n");
        set_age(&on_a, 3600);
        set_age(&on_b, 60);

        carry(&account_a, &account_b, &["sid-a"]).run();
        assert_eq!(std::fs::read_to_string(&on_b).unwrap(), "already here\n");

        std::fs::write(&on_b, "first\nsecond\n").unwrap();
        set_age(&on_b, 60);
        carry(&account_b, &account_a, &["sid-a"]).run();
        assert_eq!(std::fs::read_to_string(&on_a).unwrap(), "first\nsecond\n");
    }

    // Exercise the actual proof program, not hand-written bytes pretending to be a helper
    // attestation. The parent test runner provides Python; production never installs it.
    fn proof_program(store: &Path) -> (File, Vec<u8>) {
        proof_program_for(store, "snapshot")
    }

    fn proof_program_for(store: &Path, purpose: &str) -> (File, Vec<u8>) {
        let content = tempfile::tempfile().unwrap();
        let mut report = tempfile::tempfile().unwrap();
        let status = std::process::Command::new("python3")
            .args(["-c", PROOF_HELPER_SCRIPT])
            .arg(store)
            .args(["projects", &format!("{FORK_SID}.jsonl")])
            .arg(TRANSCRIPT_MAX_BYTES.to_string())
            .arg(purpose)
            .stdout(content.try_clone().unwrap())
            .stderr(report.try_clone().unwrap())
            .status()
            .unwrap();
        report.rewind().unwrap();
        let mut proof = Vec::new();
        report.read_to_end(&mut proof).unwrap();
        assert!(status.success(), "{}", String::from_utf8_lossy(&proof));
        (content, proof)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn fork_proof_helper_isolation_accepts_protected_root_without_a_transcript() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().canonicalize().unwrap();
        let file = seed_transcript(&store, "real", FORK_SID, "first\n");
        std::fs::remove_file(file).unwrap();
        let directory = AnchoredDir::open(&store.join("projects/real"))
            .unwrap()
            .identity()
            .unwrap();
        let (output, report) = proof_program_for(&store, "isolation");
        let host = AnchoredDir::open(&store).unwrap();
        let root = host.child_reference(Path::new("projects")).unwrap();
        let protected = store.join("projects");
        let _restore = crate::session::test_support::BlockedFolder(protected.clone());
        std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o000)).unwrap();
        if !nix::unistd::geteuid().is_root() {
            assert!(root.child_reference(Path::new("real")).is_err());
        }
        let result = accept_helper_report(&report, &host, &root);
        std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (isolation, snapshot) = result.unwrap();
        assert_eq!(isolation.directories, vec![directory]);
        assert!(isolation.files.is_empty());
        assert!(snapshot.is_none());
        assert_eq!(output.metadata().unwrap().len(), 0);
    }

    #[test]
    fn fork_proof_helper_stream_is_attested_by_actual_opened_roots() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().canonicalize().unwrap();
        seed_transcript(&store, "real", FORK_SID, "first\npartial");
        let (file, proof) = proof_program(&store);
        let host = AnchoredDir::open(&store).unwrap();
        let root = host.child_reference(Path::new("projects")).unwrap();
        #[cfg(target_os = "linux")]
        let protected = store.join("projects");
        #[cfg(target_os = "linux")]
        let permissions = std::fs::metadata(&protected).unwrap().permissions();
        #[cfg(target_os = "linux")]
        std::fs::set_permissions(
            &protected,
            std::os::unix::fs::PermissionsExt::from_mode(0o000),
        )
        .unwrap();
        let source = accept_helper_proof(&proof, file, &host, &root, &format!("{FORK_SID}.jsonl"));
        #[cfg(target_os = "linux")]
        std::fs::set_permissions(&protected, permissions).unwrap();
        let mut source = source.unwrap();
        let mut bytes = Vec::new();
        source.file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"first\npartial");
        assert_eq!(source.length, bytes.len() as u64);
        assert_eq!(
            source.relative,
            Path::new("real").join(format!("{FORK_SID}.jsonl"))
        );
        assert!(source
            .isolation
            .store
            .same_directory(&DirId::from_anchor(&host).unwrap()));
        assert!(source
            .isolation
            .root
            .same_directory(&DirId::from_anchor(&root).unwrap()));
    }

    #[test]
    fn fork_proof_helper_refuses_incomparable_or_replaced_root_and_bytes_only_report() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().canonicalize().unwrap();
        seed_transcript(&store, "real", FORK_SID, "first\n");
        let foreign = tempfile::tempdir().unwrap();
        seed_transcript(foreign.path(), "real", FORK_SID, "first\n");
        let host = AnchoredDir::open(&store).unwrap();
        let root = host.child_reference(Path::new("projects")).unwrap();
        let (file, proof) = proof_program(foreign.path());
        assert!(
            accept_helper_proof(&proof, file, &host, &root, &format!("{FORK_SID}.jsonl")).is_err()
        );
        let (file, proof) = proof_program(&store);
        let mut corrupted: serde_json::Value = serde_json::from_slice(&proof).unwrap();
        corrupted["directories"][0][1][1] = serde_json::json!(0);
        assert!(accept_helper_proof(
            &serde_json::to_vec(&corrupted).unwrap(),
            file,
            &host,
            &root,
            &format!("{FORK_SID}.jsonl"),
        )
        .is_err());
        let (file, proof) = proof_program(&store);
        std::fs::rename(store.join("projects"), store.join("old-projects")).unwrap();
        seed_transcript(&store, "real", FORK_SID, "first\n");
        assert!(
            accept_helper_proof(&proof, file, &host, &root, &format!("{FORK_SID}.jsonl")).is_err()
        );
        assert!(accept_helper_proof(
            b"",
            tempfile::tempfile().unwrap(),
            &host,
            &root,
            &format!("{FORK_SID}.jsonl")
        )
        .is_err());
    }

    #[test]
    #[serial_test::serial]
    fn fork_proof_helper_missing_optional_interpreter_refuses_instead_of_copying_bytes() {
        let _app = crate::session::test_support::isolate_app_dir();
        let bin = tempfile::tempdir().unwrap();
        // This runtime adapter deliberately executes an absent interpreter; it never emits
        // a fake successful proof or falls back to the general shell copying protocol.
        let _path = crate::session::test_support::install_login_shell_path_command(
            bin.path(),
            "docker",
            "#!/bin/sh\nexec /aoe-test-missing-proof-interpreter\n",
        );
        let source = tempfile::tempdir().unwrap();
        seed_transcript(source.path(), "real", FORK_SID, "first\n");
        let source_before = stamp_dir_for_test(source.path());
        let error = read_proven_through_helper(
            source.path(),
            "aoe-sandbox:test",
            transcript_layout("claude").unwrap(),
            FORK_SID,
        )
        .err()
        .unwrap();
        assert!(
            format!("{error:#}").contains("could not attest"),
            "{error:#}"
        );
        assert_eq!(stamp_dir_for_test(source.path()), source_before);
    }

    fn stamp_dir_for_test(path: &Path) -> (u64, u64, i64, i64, i64, i64) {
        use std::os::unix::fs::MetadataExt;

        let metadata = std::fs::metadata(path).unwrap();
        (
            metadata.dev(),
            metadata.ino(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn install_proof_runtime(protected: &Path) -> impl Sized {
        let bin = tempfile::tempdir().unwrap();
        std::fs::write(bin.path().join("locked"), protected.as_os_str().as_bytes()).unwrap();
        let path = crate::session::test_support::install_login_shell_path_command(
            bin.path(),
            "docker",
            r#"#!/bin/bash
bin="$(dirname "$0")/.."
while [ $# -gt 0 ] && [ "$1" != -c ]; do
    [ "$1" != -v ] || mount=$2
    shift
done
[ $# -gt 0 ] || exit 125
source=${mount%%:*}
args=()
for arg; do args+=("${arg//"/aoe-source"/"$source"}"); done
locked="$(cat "$bin/locked")"
chmod u+rwx "$locked" || exit 125
python3 "${args[@]}"
status=$?
chmod 000 "$locked" || exit 125
exit "$status"
"#,
        );
        (path, bin)
    }

    /// A `docker` that runs the helper's script with the local `sh` on the mounted folder,
    /// reading through mode bits as container root would.
    #[cfg(unix)]
    const FAKE_DOCKER: &str = r#"#!/bin/bash
dir="$(dirname "$0")"
case "$1" in
  rm) echo "$*" >> "$dir/rm" ;;
  run)
    printf '%s\0' "$@" > "$dir/run"
    [ -e "$dir/broken" ] && exit 125
    [ -e "$dir/stuck" ] && exec sleep 600
    while [ $# -gt 0 ] && [ "$1" != aoe-sandbox:test ]; do
      case "$1" in -v|--volume) mount=$2 ;; esac
      shift
    done
    shift
    src=${mount%%:*} rest=${mount#*:}
    args=()
    for arg; do args+=("${arg//"${rest%%:*}"/"$src"}"); done
    locked="$(cat "$dir/locked")"
    mode="$(stat -c %a "$locked" 2>/dev/null || stat -f %Lp "$locked")"
    chmod u+rwx "$locked"
    sh "${args[@]}"
    status=$?
    chmod "$mode" "$locked"
    exit $status ;;
esac
"#;

    const FORK_SID: &str = "11111111-2222-3333-4444-555555555555";

    fn unfinished_last_line(store: &Path) {
        set_age(&seed_transcript(store, "stale", FORK_SID, "stale\n"), 3600);
        seed_transcript(store, "real", FORK_SID, "a\nb\n{\"cut");
    }

    fn a_long_unfinished_last_line(store: &Path) {
        let body = format!("\n{}", "x".repeat(64 * 1024));
        seed_transcript(store, "real", FORK_SID, &body);
    }

    fn no_complete_line(store: &Path) {
        seed_transcript(store, "real", FORK_SID, "{\"cut");
    }

    fn no_file(store: &Path) {
        seed_transcript(store, "real", "another-id", "a\n");
    }

    fn no_store(_: &Path) {}

    fn over_the_size_limit(store: &Path) {
        let path = seed_transcript(store, "real", FORK_SID, "a\n");
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_len(TRANSCRIPT_MAX_BYTES as u64 + 1).unwrap();
    }

    #[cfg(unix)]
    fn only_skipped_entries(store: &Path) {
        use std::os::unix::fs::symlink;
        let outside = store.with_file_name("outside");
        let secret = seed_transcript(&outside, "real", FORK_SID, "SECRET\n");
        let projects = store.join("projects");
        for name in ["linked-file", "folder/x", "pipe"] {
            std::fs::create_dir_all(projects.join(name)).unwrap();
        }
        let leaf = format!("{FORK_SID}.jsonl");
        symlink(&secret, projects.join("linked-file").join(&leaf)).unwrap();
        symlink(secret.parent().unwrap(), projects.join("linked-dir")).unwrap();
        std::fs::create_dir(projects.join("folder").join(&leaf)).unwrap();
        let fifo = projects.join("pipe").join(&leaf);
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
    }

    #[cfg(unix)]
    fn skipped_entries_beside_a_regular_file(store: &Path) {
        set_age(&seed_transcript(store, "real", FORK_SID, "a\nb\n"), 3600);
        only_skipped_entries(store);
    }

    fn entries(root: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(root).into_iter().flatten() {
            let path = entry.unwrap().path();
            let meta = path.symlink_metadata().unwrap();
            if meta.is_dir() {
                found.extend(entries(&path));
            } else {
                found.push((path, meta.len(), meta.modified().unwrap()));
            }
        }
        found.sort();
        found
    }

    fn helper_argv_problems(argv: &str, source: &Path) -> Vec<String> {
        let args: Vec<&str> = argv.split('\0').collect();
        let pair = |flag: &str, value: &str| args.windows(2).any(|w| w == [flag, value]);
        let mounts: Vec<&str> = args
            .windows(2)
            .filter(|w| ["-v", "--volume", "--mount"].contains(&w[0]))
            .map(|w| w[1])
            .collect();
        let prefix = format!("{}:", source.display());
        let mut problems = Vec::new();
        if !pair("--network", "none") || !pair("--user", "0") {
            problems.push("helper needs `--network none --user 0`".to_string());
        }
        if !pair("--log-driver", "none") {
            problems.push("the runtime would log the conversation".to_string());
        }
        let read_only = |m: &str| m.ends_with(":ro") || m.ends_with(":ro,z");
        if !matches!(mounts[..], [m] if m.starts_with(&prefix) && read_only(m)) {
            problems.push(format!("helper mounts {mounts:?}"));
        }
        if !args.iter().any(|a| a.contains("/proc/self/fd/3")) {
            problems.push("helper script does not check the file it opened".to_string());
        }
        problems
    }

    type Plant = fn(&Path);
    /// What is planted, the folder AoE is denied, the copied text or part of the reason, and
    /// the helper's fault.
    type Row<'a> = (Plant, Option<&'a str>, Result<&'a str, &'a str>, &'a str);

    #[cfg(unix)]
    fn lock(bin: &Path, path: PathBuf) -> crate::session::test_support::BlockedFolder {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(bin.join("locked"), path.to_str().unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        crate::session::test_support::BlockedFolder(path)
    }

    fn fork_child() -> (Instance, PathBuf) {
        let mut child = Instance::new("child", "/tmp");
        child.tool = "claude".into();
        child.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
        child.sandbox_info.as_mut().unwrap().image = "aoe-sandbox:test".into();
        let home = dirs::home_dir().unwrap();
        let store = container_config::sandbox_store_dir("claude", &home, None, &child.id);
        let store = store.unwrap().unwrap();
        std::fs::create_dir_all(&store).unwrap();
        (child, store)
    }

    fn contents(root: &Path) -> Vec<(PathBuf, String)> {
        entries(root)
            .into_iter()
            .map(|(path, ..)| {
                let body = std::fs::read_to_string(&path).unwrap();
                (path.strip_prefix(root).unwrap().to_path_buf(), body)
            })
            .collect()
    }

    fn stuck_helper_problem(bin: &Path, argv: &str) -> Option<String> {
        let args: Vec<&str> = argv.split('\0').collect();
        let name = args.windows(2).find(|w| w[0] == "--name").map(|w| w[1]);
        let removed = std::fs::read_to_string(bin.join("rm")).unwrap_or_default();
        (!name.is_some_and(|name| removed.contains(name)))
            .then(|| format!("stuck helper {name:?} not removed: {removed:?}"))
    }

    #[cfg(unix)]
    fn fork_row_problems(bin: &Path, (plant, locked, expected, fault): Row) -> Vec<String> {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join("source");
        plant(&source);
        let before = entries(&source);
        for name in ["run", "rm", "broken", "stuck", "locked"] {
            crate::session::test_support::remove_fixture_file_if_present(bin.join(name));
        }
        if !fault.is_empty() {
            std::fs::write(bin.join(fault), "").unwrap();
        }
        let restore = locked.map(|relative| lock(bin, source.join(relative)));
        let (child, store) = fork_child();
        let result = copy_fork_conversation(&source, &child, FORK_SID);
        drop(restore);

        let mut wrong = Vec::new();
        match (result.err().map(|error| format!("{error:#}")), expected) {
            (None, Ok(_)) => {}
            (Some(error), Err(reason)) if error.contains(reason) => {}
            (error, _) => wrong.push(format!("returned {error:?}")),
        }
        let file = PathBuf::from(format!("projects/real/{FORK_SID}.jsonl"));
        let wanted: Vec<_> = expected
            .ok()
            .map(|body| (file, body.to_string()))
            .into_iter()
            .collect();
        let copied = contents(&store);
        if copied != wanted {
            wrong.push(format!("child store holds {copied:?}"));
        }
        if entries(&source) != before {
            wrong.push("source store changed".to_string());
        }
        let argv = std::fs::read_to_string(bin.join("run")).ok();
        match (&argv, locked) {
            (Some(argv), Some(_)) => wrong.extend(helper_argv_problems(argv, &source)),
            (None, None) => {}
            _ => wrong.push(format!("helper ran: {}", argv.is_some())),
        }
        if fault == "stuck" {
            wrong.extend(stuck_helper_problem(bin, argv.as_deref().unwrap_or("")));
        }
        wrong
    }

    /// The host's store keeps the copy an earlier fork left, unlike a new sandbox's.
    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial]
    fn a_later_host_fork_gets_what_its_sandboxed_source_wrote_since() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        let bin = tempfile::tempdir().unwrap();
        use crate::session::test_support::install_login_shell_path_command as install;
        let _docker = install(bin.path(), "docker", FAKE_DOCKER);
        let _claude = install(bin.path(), "claude", "#!/bin/sh\nexit 1\n");
        let project = bin.path().canonicalize().unwrap();
        let source = project.join("source");
        let mut child = Instance::new("fork", project.to_str().unwrap());
        child.tool = "claude".into();
        let destination = child.attested_carry_destination().unwrap();
        let mut parent = ConversationBinding::unknown(FORK_SID);
        parent.provenance = crate::session::ConversationProvenance::Observed;
        parent.execution = Some(ExecutionBinding {
            stores: vec![source.clone()],
            ..destination.clone()
        });
        child.resume_intent = crate::session::ResumeIntent::Fork {
            from: FORK_SID.into(),
        };
        child.resume_binding = Some(parent);
        let copy = destination.stores[0].join(format!("projects/real/{FORK_SID}.jsonl"));
        let fork_reads = |locked: bool| {
            let _restore = locked.then(|| lock(&bin.path().join("bin"), source.join("projects")));
            let mut fork = child.clone();
            copy_sandboxed_fork_parent(&mut fork, "aoe-sandbox:test")
                .unwrap_or_else(|error| panic!("{error:#}"));
            let execution = fork.resume_binding.unwrap().execution.unwrap();
            assert_eq!(execution.stores, destination.stores);
            std::fs::read_to_string(&copy).unwrap()
        };

        // Written before the first copy is made, as during it. The first forks run together.
        set_age(&seed_transcript(&source, "real", FORK_SID, "a\n"), 3600);
        let layout = transcript_layout("claude").unwrap();
        let store = &destination.stores[0];
        std::fs::create_dir_all(store).unwrap();
        let first = || {
            let existing = Existing::ReplaceOlder;
            copy_conversation(&source, store, layout, FORK_SID, "none", false, existing)
        };
        std::thread::scope(|scope| {
            let forks: Vec<_> = (0..8).map(|_| scope.spawn(first)).collect();
            for fork in forks {
                fork.join().unwrap().unwrap();
            }
        });
        assert_eq!(fork_reads(false), "a\n");
        for (locked, written, age, read) in [
            (false, "a\nb\n{\"cut", 1800, "a\nb\n"),
            (true, "a\nb\nc\n{\"cut", 900, "a\nb\nc\n"),
            (true, "a\nb\nc\nd\n", 600, "a\nb\nc\nd\n"),
        ] {
            set_age(&seed_transcript(&source, "real", FORK_SID, written), age);
            assert_eq!(fork_reads(locked), read, "locked: {locked}");
        }

        std::fs::write(&copy, "continued on the host\n").unwrap();
        assert_eq!(fork_reads(true), "continued on the host\n");
    }

    #[test]
    fn a_copy_in_the_same_second_keeps_the_longer_conversation() {
        let relative = Path::new("projects/real/sid.jsonl");
        for (case, copied, copied_ms, incoming, incoming_ms, kept) in [
            ("older snapshot last", "a\nb\n", 5000, "a\n", 5000, "a\nb\n"),
            ("newer snapshot last", "a\n", 5000, "a\nb\n", 5000, "a\nb\n"),
            ("direct, then helper", "a\n", 5100, "a\nb\n", 5000, "a\nb\n"),
            ("host turn, then direct", "h\n", 5900, "a\nb\n", 5100, "h\n"),
            ("host turn, same length", "h\n", 5000, "a\n", 5000, "h\n"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let target = AnchoredDir::open(&temp.path().canonicalize().unwrap()).unwrap();
            for (body, ms) in [(copied, copied_ms), (incoming, incoming_ms)] {
                let modified = std::time::UNIX_EPOCH + Duration::from_millis(ms);
                let time = CopyTime::Source {
                    len: body.len() as u64,
                };
                let mut reader = body.as_bytes();
                let published =
                    publish_newer(&target, relative, &mut reader, Some(modified), time).unwrap();
                assert!(published, "{case}");
            }
            let read = std::fs::read_to_string(temp.path().join(relative)).unwrap();
            assert_eq!(read, kept, "{case}");
        }
    }

    #[test]
    fn a_source_cut_while_it_is_copied_fails_the_copy() {
        let temp = tempfile::tempdir().unwrap();
        let path = seed_transcript(temp.path(), "real", FORK_SID, "a\nb\n");
        let mut lines = complete_lines(File::open(&path).unwrap(), 4).unwrap();
        let source = File::options().write(true).open(&path).unwrap();
        source.set_len(3).unwrap();

        assert_eq!(lines.read(&mut [0]).unwrap(), 1);
        let error = lines.read_to_end(&mut Vec::new()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    #[serial_test::serial]
    fn a_fork_id_that_leaves_its_folder_is_never_copied() {
        let _app = crate::session::test_support::isolate_app_dir();
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap();
        seed_transcript(&source, "real", FORK_SID, "a\n");
        std::fs::write(source.join("projects/escape.jsonl"), "secret\n").unwrap();
        let (child, store) = fork_child();

        let error = copy_fork_conversation(&source, &child, "../escape").unwrap_err();
        assert!(format!("{error:#}").contains("file name"), "{error:#}");
        assert!(contents(&store).is_empty());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_link_at_the_copys_destination_refuses_the_fork() {
        let _app = crate::session::test_support::isolate_app_dir();
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap();
        seed_transcript(&source, "real", FORK_SID, "a\n");
        let (child, store) = fork_child();
        let link = seed_transcript(&store, "real", FORK_SID, "");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("elsewhere", &link).unwrap();

        let error = copy_fork_conversation(&source, &child, FORK_SID).unwrap_err();
        assert!(format!("{error:#}").contains("already has"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_fork_copies_complete_lines_of_a_regular_file_or_refuses() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        let bin = tempfile::tempdir().unwrap();
        let _path = crate::session::test_support::install_login_shell_path_command(
            bin.path(),
            "docker",
            FAKE_DOCKER,
        );
        let file = format!("projects/real/{FORK_SID}.jsonl");
        let (direct, denied, copy) = (None, Some("projects"), Ok("a\nb\n"));
        let mut rows: Vec<Row> = Vec::new();
        for locked in [direct, denied] {
            rows.push((unfinished_last_line, locked, copy, ""));
            rows.push((skipped_entries_beside_a_regular_file, locked, copy, ""));
            rows.push((a_long_unfinished_last_line, locked, Ok("\n"), ""));
            rows.push((no_complete_line, locked, Err("no complete line"), ""));
            rows.push((no_file, locked, Err("no file for this"), ""));
            rows.push((over_the_size_limit, locked, Err("2 GiB copy limit"), ""));
            rows.push((only_skipped_entries, locked, Err("not a regular file"), ""));
        }
        rows.push((unfinished_last_line, Some("projects/real"), copy, ""));
        rows.push((unfinished_last_line, Some(&file), copy, ""));
        rows.push((no_store, direct, Err("folder no longer exists"), ""));
        let unread = Err("has the sandbox image");
        rows.push((unfinished_last_line, denied, unread, "broken"));
        rows.push((unfinished_last_line, denied, unread, "stuck"));
        // The helper's script reads /proc, which only its Linux container has.
        rows.retain(|row| cfg!(target_os = "linux") || row.1.is_none());

        let problems: Vec<String> = rows
            .into_iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let (locked, fault) = (row.1, row.3);
                let wrong = fork_row_problems(&bin.path().join("bin"), row);
                (!wrong.is_empty())
                    .then(|| format!("row {index} {locked:?} {fault}: {}", wrong.join("; ")))
            })
            .collect();
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }
}
