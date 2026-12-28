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

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aoe_plugin_api::agent_integration::TranscriptLayout;

use crate::agents::{native_definition, AgentDef};
use crate::session::capture::is_valid_session_id;
use crate::session::capture::store::{host_store, transcript_layout, transcripts_by_id};
use crate::session::config::container_config;
use crate::session::config::profile_config::resolve_config_or_warn;
use crate::session::{AnchoredDir, ConversationBinding, ExecutionBinding, Instance};

/// Claude refuses to open a transcript it cannot fit in memory long before
/// this, so the cap only exists to keep [`AnchoredDir::open_regular`] bounded.
const TRANSCRIPT_MAX_BYTES: usize = 2 * 1024 * 1024 * 1024;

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

/// Whether this row has a conversation AoE could carry, independent of which
/// tool the restart picks.
///
/// Sandboxed rows still on the shared store layout are excluded: their store
/// moves to its private location during the next launch, after the point a
/// restart could seed it, so a copy staged beforehand would land beside the
/// move rather than in it.
fn is_carry_eligible(instance: &Instance) -> bool {
    // Registry semantics, like `is_account_swap`: the carry moves a
    // transcript for any alias of a transcript-carrying agent, regardless of
    // how the launch command resolves. Native execution identity is a
    // launch-time contract, not a carry-time one.
    carry_agent(
        &instance.source_profile,
        &instance.tool,
        &instance.detect_as,
    )
    .is_some_and(|agent| transcript_layout(agent.name).is_some())
        && !instance.sandbox_store_move_pending()
        && !conversation_ids(instance).is_empty()
}

/// What a restart does with the conversation when it changes the tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSwap {
    /// Park the outgoing tool's ids under its name and pick up whatever was
    /// parked for the incoming one. Where a swap lands unless every part of a
    /// carry holds, starting with the new tool running the same agent.
    Park,
    /// Keep the conversation: only the account changed. Carries the copy that
    /// puts the transcript where the incoming account looks for it, unless
    /// both accounts already share one config root.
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
        || !is_carry_eligible(instance)
        // Only ACP resumes under a launch that declares no `resume`.
        || (!instance.is_structured() && {
            let mut swapped = instance.clone();
            swapped.source_profile = new_profile.to_owned();
            swapped.swap_account_from(new_tool, launched.is_some());
            if let Some(command) = command {
                command.clone_into(&mut swapped.command);
            }
            !swapped.declaration_resumes()
        })
        // An earlier sidecar launch recorded no store: refuse before the pane is stopped.
        || known.iter().any(|binding| {
            let execution = binding.execution.as_ref();
            execution.is_some_and(|execution| execution.stores.is_empty())
        })
    {
        return ToolSwap::Park;
    }
    let (Some(agent), Some(home)) = (
        carry_agent(
            &instance.source_profile,
            &instance.tool,
            &instance.detect_as,
        ),
        dirs::home_dir(),
    ) else {
        return ToolSwap::Park;
    };
    let Some(layout) = transcript_layout(agent.name) else {
        return ToolSwap::Park;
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
        return ToolSwap::Park;
    };
    if source_root == target_root && known.is_empty() {
        return ToolSwap::KeepConversation(None);
    }
    ToolSwap::KeepConversation(Some(ConversationCarry {
        agent: agent.name,
        layout,
        source_root,
        target_root,
        session_ids: conversation_ids(instance),
        required: false,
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
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let layout = transcript_layout("claude").unwrap();
    let cwd = crate::session::capture::canonicalize_or_raw(&project);
    let agents = crate::acp::AgentRegistry::with_defaults();
    let mut recorded = None;
    for (tool, detect_as, new_tool, from, to, sid) in [
        ("claude", "", "b", "source", "destination", "sid-a"),
        ("b", "claude", "claude", "destination", "source", "sid-b"),
    ] {
        let at = |root: &str| {
            let cwd = cwd.to_string_lossy();
            crate::session::capture::store::transcript_path(layout, &home.join(root), &cwd, sid)
        };
        std::fs::create_dir_all(at(from).parent().unwrap()).unwrap();
        std::fs::write(at(from), sid).unwrap();
        let mut instance = Instance::new("sidecar", project.to_str().unwrap());
        instance.source_profile = profile.clone();
        instance.tool = tool.into();
        instance.detect_as = detect_as.into();
        instance.command = "claude".into();
        instance.agent_session_id = Some(sid.into());
        assert!(instance.terminal_resumes_acp_transcript(&agents, "claude"));
        assert!(instance
            .asserted_resume_binding(sid, Some(&home.join(to)))
            .is_err());
        let binding = instance
            .asserted_resume_binding(sid, Some(&home.join(from)))
            .expect("--store binds under the takeover");
        instance.agent_session_binding = Some(binding);
        recorded.get_or_insert_with(|| instance.clone());

        let swap = classify(&instance, &profile, new_tool);
        let ToolSwap::KeepConversation(Some(carry)) = swap else {
            panic!("{tool} must carry, got {swap:?}");
        };
        instance.swap_account(new_tool);
        assert!(carry.run_for(&mut instance).unwrap());
        assert_eq!(std::fs::read_to_string(at(to)).unwrap(), sid);
        let execution = instance.agent_session_binding.unwrap().execution.unwrap();
        assert_eq!(execution.stores, [home.join(to).canonicalize().unwrap()]);
    }

    // An earlier sidecar launch recorded no store, so there is nothing to relocate from.
    let mut instance = recorded.unwrap();
    let binding = instance.agent_session_binding.as_mut().unwrap();
    binding.execution.as_mut().unwrap().stores.clear();
    assert_eq!(classify(&instance, &profile, "b"), ToolSwap::Park);
}

#[cfg(test)]
#[test]
#[serial_test::serial]
fn a_resume_less_takeover_carries_only_a_structured_row_onto_claude() {
    let (_guards, home, profile) = takeover_accounts("");
    let sid = "11111111-2222-3333-4444-555555555555";
    let mut instance = Instance::new("resume-less", home.to_str().unwrap());
    instance.source_profile = profile.clone();
    instance.agent_session_id = Some(sid.into());
    // A swap, then the repair of a row whose worker still runs as `b`.
    for (tool, detect_as, agent_name) in [("b", "claude", None), ("claude", "", Some("b"))] {
        instance.tool = tool.into();
        instance.detect_as = detect_as.into();
        instance.agent_name = agent_name.map(Into::into);
        assert_eq!(
            classify(&instance, &profile, "claude"),
            ToolSwap::Park,
            "{tool}"
        );
    }
    // A stored command that is not the declared one launches the built-in, which resumes.
    instance.tool = "b".into();
    instance.detect_as = "claude".into();
    instance.agent_name = None;
    instance.command = "claude --model sonnet".into();
    let swap = classify(&instance, &profile, "claude");
    assert!(
        matches!(swap, ToolSwap::KeepConversation(Some(_))),
        "{swap:?}"
    );
    instance.command = String::new();
    instance.tool = "claude".into();
    instance.detect_as = String::new();
    instance.agent_name = Some("b".into());
    instance.view = crate::session::View::Structured;
    instance.acp_session_id = Some(sid.into());
    let swap = classify(&instance, &profile, "claude");
    assert!(
        matches!(swap, ToolSwap::KeepConversation(Some(_))),
        "{swap:?}"
    );
    let agents = crate::acp::AgentRegistry::with_defaults();
    assert!(instance.acp_transcript_cli_resumable(&agents, "claude"));
    assert!(!instance.terminal_resumes_acp_transcript(&agents, "claude"));

    // An overridden command launches without the declaration, so it resumes.
    crate::session::config::update_config(|config| {
        let overrides = &mut config.session.agent_command_override;
        overrides.insert("claude".into(), "claude".into());
    })
    .unwrap();
    instance.view = crate::session::View::Terminal;
    instance.tool = "b".into();
    instance.detect_as = "claude".into();
    instance.agent_name = None;
    let swap = classify(&instance, &profile, "claude");
    assert!(
        matches!(swap, ToolSwap::KeepConversation(Some(_))),
        "{swap:?}"
    );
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
    let observed = instance
        .asserted_resume_binding(sid, Some(&source))
        .unwrap()
        .execution;
    instance.view = crate::session::View::Structured;
    instance.acp_session_id = Some(sid.into());
    let agents = crate::acp::AgentRegistry::with_defaults();
    assert!(instance.record_observed_acp_store(&agents, sid, observed.as_ref()));
    let state = instance.terminal_keep_context_state(None).unwrap();
    assert_eq!(
        state.binding.unwrap().execution.unwrap().stores,
        [source.canonicalize().unwrap()]
    );
}

/// A plugin takeover of `claude` that declares its store hides the built-in from listings.
#[cfg(test)]
#[test]
#[serial_test::serial]
fn a_takeover_of_claude_keeps_store_routing_and_account_carry() {
    let (_guards, home, profile) = takeover_accounts("");
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let sid = "11111111-2222-3333-4444-555555555555";
    let layout = transcript_layout("claude").unwrap();
    let cwd = crate::session::capture::canonicalize_or_raw(&project);
    let at = |root: &str| {
        let cwd = cwd.to_string_lossy();
        crate::session::capture::store::transcript_path(layout, &home.join(root), &cwd, sid)
    };
    std::fs::create_dir_all(at("source").parent().unwrap()).unwrap();
    std::fs::write(at("source"), "conversation\n").unwrap();
    let mut instance = Instance::new("carry", project.to_str().unwrap());
    instance.source_profile = profile.clone();
    instance.tool = "claude".into();
    instance.command = "claude".into();
    instance.agent_session_id = Some(sid.into());
    instance.agent_session_binding = Some(
        instance
            .asserted_resume_binding(sid, Some(&home.join("source")))
            .expect("--store binds under the takeover"),
    );
    // A view switch keeps the conversation when both hold.
    let agents = crate::acp::AgentRegistry::with_defaults();
    assert!(instance.acp_transcript_cli_resumable(&agents, "claude"));
    assert_eq!(
        instance.claude_transcript_on_disk("claude", sid),
        Some(true)
    );
    let swap = classify(&instance, &profile, "b");
    let ToolSwap::KeepConversation(Some(carry)) = swap else {
        panic!("an account swap must plan a carry, got {swap:?}");
    };
    instance.swap_account("b");
    carry.run_for(&mut instance).unwrap();
    assert_eq!(
        std::fs::read_to_string(at("destination")).unwrap(),
        "conversation\n"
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
        let source = AnchoredDir::open(&self.source_root)
            .with_context(|| format!("opening {}", self.source_root.display()))?;
        std::fs::create_dir_all(&self.target_root)
            .with_context(|| format!("creating {}", self.target_root.display()))?;
        let target = AnchoredDir::open(&self.target_root)
            .with_context(|| format!("opening {}", self.target_root.display()))?;
        let mut confirmed = HashSet::new();
        for session_id in &self.session_ids {
            let (relatives, capped) = transcripts_by_id(self.layout, &source, session_id)?;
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
            if copied {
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
        let destination = self.attested_destination(instance)?;
        let fork_parent = instance.unwritten_fork_parent();
        let unwritten_fork = fork_parent.is_some();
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
            let mut rest = self.clone();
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
                self.copy_planned()?;
            }
        }
        if relocated {
            let [agent, resume] = bindings;
            if !unwritten_fork {
                instance.agent_session_binding = agent;
            }
            instance.resume_binding = resume;
        }
        Ok(relocated)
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
        let _ = self.execute().map_err(|error| {
            tracing::warn!(
                target: "session.store",
                source = %self.source_root.display(),
                target = %self.target_root.display(),
                error = %format_args!("{error:#}"),
                "could not carry the conversation to the new account; the agent starts fresh there"
            );
        });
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
        let (relatives, capped) = transcripts_by_id(layout, &source, &binding.session_id)?;
        anyhow::ensure!(
            !capped,
            "could not carry conversation {}: its transcripts may lie beyond the scanned project directories",
            binding.session_id
        );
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

/// Put a terminal fork's parent conversation on the store the child launches
/// on. The fork resumes the parent's id there, and the child's binding is
/// recorded from that launch, so a parent bound to another account's store
/// would leave the child recorded on a store it never wrote to. A child whose
/// launch cannot be attested as a host one of the parent's agent carries nothing:
/// the launch resolves the same execution and refuses it with its own message.
pub(crate) fn carry_fork_parent(instance: &mut Instance) -> Result<()> {
    let mut binding = [instance.resume_binding.clone()];
    let parent = binding[0]
        .as_ref()
        .filter(|binding| binding.is_known())
        .and_then(|binding| binding.execution.as_ref())
        .and_then(|execution| {
            Some((
                execution.agent.clone(),
                transcript_layout(&execution.agent)?,
            ))
        });
    let Some((parent_agent, layout)) = parent else {
        return Ok(());
    };
    let destination = match instance.attested_carry_destination() {
        Ok(destination) if destination.agent == parent_agent => destination,
        Ok(_) => return Ok(()),
        Err(error) => {
            tracing::debug!(target: "session.store", error = %error, "fork child has no attestable destination; leaving the conversation to the launch checks");
            return Ok(());
        }
    };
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
    if let Some(parent) = relative.parent() {
        target.ensure_dir(parent)?;
    }
    let replace = match (target.regular_modified(relative)?, incoming) {
        // Nothing there, or nothing readable there: publish without replacing,
        // so a writer that lands one first keeps it.
        (None, _) => None,
        (Some(existing), Some(incoming)) if incoming > existing => Some(existing),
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
    let copied = std::io::copy(&mut reader, &mut writer)
        .and_then(|_| writer.sync_all())
        .map_err(anyhow::Error::from)
        .and_then(|()| target.publish_staged(&staging, relative, replace));
    match copied {
        Ok(true) => Ok(true),
        // A replace that lost to a concurrent writer left a newer live copy.
        Ok(false) if replace.is_some() => Ok(target.regular_exists(relative)),
        Ok(false) => Ok(false),
        Err(error) => {
            let _ = target.remove_file(&staging);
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

    /// A capped scan may miss other directories' transcripts, so the binding must not move.
    #[test]
    fn a_capped_scan_does_not_relocate_a_known_binding() {
        let temp = tempfile::tempdir().unwrap();
        let (source, target) = (temp.path().join("source"), temp.path().join("target"));
        seed_transcript(&source, "-w", "sid", "x\n");
        for i in 1..4096 {
            std::fs::create_dir(source.join(format!("projects/{i}"))).unwrap();
        }
        let execution = |store: &Path| ExecutionBinding {
            agent: "claude".into(),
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
            execution: Some(execution(&source)),
        })];
        let layout = transcript_layout("claude").unwrap();
        let result = relocate_known_bindings(&execution(&target), &mut bindings, layout);
        assert!(result.is_err(), "{result:?}");
        let [binding] = bindings;
        assert_eq!(binding.unwrap().execution.unwrap().stores, [source]);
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
}
