//! The name-keyed managed argv policy the launch declarations replaced, kept
//! as an oracle: every native agent must answer a fixed argv corpus as it did.

mod legacy {
    use anyhow::{bail, Context, Result};

    use crate::agents::AgentDef;

    const PRIME_VALUE_OPTIONS: &[&str] = &[
        "--model",
        "--provider",
        "--api-key",
        "--models",
        "--thinking",
        "--system-prompt",
        "--append-system-prompt",
        "--goal",
        "--goal-token-budget",
        "--autonomous-gate",
        "--autonomous-gate-retries",
        "--autonomous-gate-timeout-ms",
        "--autonomous-max-continuations",
        "--autonomous-max-turns",
        "--autonomous-max-tokens",
        "--autonomous-timeout-ms",
        "--skill",
        "--prompt-template",
        "--theme",
        "--session-dir",
        "--cwd",
        "--mode",
    ];

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ManagedArgumentPolicy {
        Claude,
        Codex,
        OpenCode,
        Omp,
        Prime,
        Pi,
        Generic,
    }

    fn managed_argument_policy(agent: &AgentDef<'_>) -> ManagedArgumentPolicy {
        use crate::agents::SessionCaptureBackend::{
            Claude, Codex, ExtensionSidecar, Gemini, Hermes, HookSidecar, Kimi, Omp, OpenCode, Pi,
            PrimeAgent,
        };
        let backend = agent
            .session_support
            .and_then(|support| support.capture)
            .map(|capture| capture.backend);
        let backend_policy = match backend {
            Some(Omp) => Some(ManagedArgumentPolicy::Omp),
            Some(Pi) => Some(ManagedArgumentPolicy::Pi),
            Some(PrimeAgent) => Some(ManagedArgumentPolicy::Prime),
            Some(Codex) => Some(ManagedArgumentPolicy::Codex),
            Some(OpenCode) => Some(ManagedArgumentPolicy::OpenCode),
            Some(Claude) => Some(ManagedArgumentPolicy::Claude),
            Some(Gemini | HookSidecar | Hermes | Kimi) => Some(ManagedArgumentPolicy::Generic),
            // A plugin-declared agent has no core argv table; the tool-name fallback
            // below still recognizes a tool core knows.
            Some(ExtensionSidecar) | None => None,
        };
        if let Some(policy) = backend_policy {
            return policy;
        }
        match agent.name {
            "omp" => ManagedArgumentPolicy::Omp,
            "pi" => ManagedArgumentPolicy::Pi,
            "prime-agent" => ManagedArgumentPolicy::Prime,
            "codex" => ManagedArgumentPolicy::Codex,
            "opencode" => ManagedArgumentPolicy::OpenCode,
            "claude" => ManagedArgumentPolicy::Claude,
            _ => ManagedArgumentPolicy::Generic,
        }
    }

    pub(super) fn validate(agent: &AgentDef<'_>, words: &[String]) -> Result<Option<String>> {
        let policy = managed_argument_policy(agent);
        let mut index = 0;
        let mut session_dir = None;
        while index < words.len() {
            let word = &words[index];
            // OMP sends a bare word as a turn and selects no store with it, so a
            // positional startup prompt stays attestable.
            if policy == ManagedArgumentPolicy::Omp && !word.starts_with('-') {
                index += 1;
                continue;
            }
            let (key, inline) = word
                .split_once('=')
                .map_or((word.as_str(), None), |(key, value)| (key, Some(value)));
            let (values, switches): (&[&str], &[&str]) = match policy {
                ManagedArgumentPolicy::Claude => (
                    &[
                        "--model",
                        "--fallback-model",
                        "--effort",
                        "--permission-mode",
                        "--append-system-prompt",
                        "--system-prompt",
                    ],
                    &[
                        "--dangerously-skip-permissions",
                        "--allow-dangerously-skip-permissions",
                        "--verbose",
                        "--strict-mcp-config",
                    ],
                ),
                ManagedArgumentPolicy::Codex => (
                    &[
                        "--model",
                        "-m",
                        "--sandbox",
                        "-s",
                        "--ask-for-approval",
                        "-a",
                        "--config",
                        "-c",
                    ],
                    &[
                        "--full-auto",
                        "--dangerously-bypass-approvals-and-sandbox",
                        "--yolo",
                        "--search",
                        "--no-alt-screen",
                        "--no-daemon",
                        "--verbose",
                    ],
                ),
                ManagedArgumentPolicy::OpenCode => (
                    &["--model", "-m", "--agent", "--prompt"],
                    &[
                        "--auto",
                        "--yolo",
                        "--dangerously-skip-permissions",
                        "--verbose",
                    ],
                ),
                ManagedArgumentPolicy::Omp => (
                    &[
                        "--model",
                        "--thinking",
                        "-m",
                        "--system-prompt",
                        "--append-system-prompt",
                        "--agent",
                        "--session-dir",
                        "--profile",
                        "--cwd",
                    ],
                    &["--yolo", "--dangerously-skip-permissions", "--verbose"],
                ),
                ManagedArgumentPolicy::Prime => (
                    PRIME_VALUE_OPTIONS,
                    &[
                        "--offline",
                        "--verbose",
                        "--print",
                        "-p",
                        "--autonomous",
                        "--no-skills",
                        "-ns",
                        "--no-prompt-templates",
                        "-np",
                        "--no-themes",
                        "--no-context-files",
                        "-nc",
                    ],
                ),
                ManagedArgumentPolicy::Pi => (
                    &[
                        "--model",
                        "--thinking",
                        "-m",
                        "--system-prompt",
                        "--append-system-prompt",
                        "--agent",
                        "--session-dir",
                    ],
                    &[
                        "--yolo",
                        "--dangerously-skip-permissions",
                        "--allow-all-tools",
                        "--trust-all-tools",
                        "--verbose",
                    ],
                ),
                ManagedArgumentPolicy::Generic => (
                    &[
                        "--model",
                        "-m",
                        "--system-prompt",
                        "--append-system-prompt",
                        "--agent",
                        "--session-dir",
                    ],
                    &[
                        "--yolo",
                        "--dangerously-skip-permissions",
                        "--allow-all-tools",
                        "--trust-all-tools",
                        "--verbose",
                    ],
                ),
            };
            if policy == ManagedArgumentPolicy::Claude && key == "--mcp-config" {
                anyhow::ensure!(
                    inline.is_none_or(|value| !value.is_empty() && !value.starts_with('-')),
                    "Claude MCP configuration is missing its value"
                );
                let mut has_value = inline.is_some();
                while let Some(value) = words.get(index + 1).filter(|value| !value.starts_with('-'))
                {
                    anyhow::ensure!(!value.is_empty(), "Claude MCP configuration is empty");
                    index += 1;
                    has_value = true;
                }
                anyhow::ensure!(has_value, "Claude MCP configuration is missing its value");
            } else if values.contains(&key) {
                anyhow::ensure!(
                    policy != ManagedArgumentPolicy::Prime || inline.is_none(),
                    "Prime options require a separate value"
                );
                anyhow::ensure!(
                    policy != ManagedArgumentPolicy::Pi || key != "--thinking" || inline.is_none(),
                    "pi requires --thinking and its value as separate arguments"
                );
                let value = if let Some(value) = inline {
                    value
                } else {
                    index += 1;
                    words
                        .get(index)
                        .context("managed command option is missing its value")?
                };
                if policy == ManagedArgumentPolicy::Prime {
                    let option_text = matches!(key, "--system-prompt" | "--append-system-prompt");
                    let dash_text = matches!(key, "--goal" | "--autonomous-gate");
                    anyhow::ensure!(
                        value != "--"
                            && (option_text
                                || if dash_text {
                                    !value.starts_with("--")
                                } else {
                                    !value.starts_with('-')
                                }),
                        "Prime option {key} is missing its value"
                    );
                    anyhow::ensure!(
                        key != "--mode" || matches!(value, "text" | "json"),
                        "Prime terminal mode is not supported for a managed conversation"
                    );
                }
                if key == "--session-dir" {
                    anyhow::ensure!(
                        matches!(
                            policy,
                            ManagedArgumentPolicy::Pi
                                | ManagedArgumentPolicy::Omp
                                | ManagedArgumentPolicy::Prime
                        ),
                        "this agent does not support a managed session directory"
                    );
                    session_dir = Some(value.to_owned());
                }
                if policy == ManagedArgumentPolicy::Codex && matches!(key, "--config" | "-c") {
                    let (setting, _) = value
                        .split_once('=')
                        .context("Codex config requires key=value")?;
                    anyhow::ensure!(
                        [
                            "developer_instructions",
                            "model",
                            "model_reasoning_effort",
                            "model_reasoning_summary",
                            "model_verbosity",
                            "service_tier"
                        ]
                        .contains(&setting),
                        "Codex configuration key {setting} is not supported for a managed conversation"
                    );
                }
            } else if (switches.contains(&key) && inline.is_none())
                || (index == 0 && agent.launch_subcommand == Some(word.as_str()))
            {
            } else if !word.starts_with('-')
                && index + 1 == words.len()
                && matches!(
                    policy,
                    ManagedArgumentPolicy::Claude | ManagedArgumentPolicy::Codex
                )
            {
                let commands: &[&str] = if policy == ManagedArgumentPolicy::Claude {
                    &[
                        "agents",
                        "attach",
                        "auth",
                        "auto-mode",
                        "doctor",
                        "gateway",
                        "import",
                        "install",
                        "logs",
                        "mcp",
                        "plugin",
                        "plugins",
                        "project",
                        "respawn",
                        "rm",
                        "setup-token",
                        "stop",
                        "kill",
                        "ultrareview",
                        "update",
                        "upgrade",
                    ]
                } else {
                    &[
                        "resume",
                        "fork",
                        "exec",
                        "cloud",
                        "app-server",
                        "login",
                        "logout",
                        "mcp",
                        "mcp-server",
                        "completion",
                        "debug",
                        "apply",
                        "sandbox",
                        "review",
                    ]
                };
                anyhow::ensure!(
                    !commands.contains(&word.as_str()),
                    "native subcommand {word} is not supported for a managed conversation"
                );
            } else {
                bail!("argument {key} is not supported for a managed {} conversation; remove native selectors and unsupported context overrides", agent.name);
            }
            index += 1;
        }
        Ok(session_dir)
    }

    pub(super) fn selector(agent: &crate::agents::AgentDef, words: &[String]) -> Option<String> {
        let strategy = agent.session_support.as_ref()?.resume;
        let flag_present = |flag: &str| {
            words.iter().skip(1).any(|word| {
                word == flag
                    || word
                        .strip_prefix(flag)
                        .is_some_and(|rest| rest.starts_with('='))
            })
        };
        if agent.name == "claude" {
            if let Some(selector) = [
                "-c",
                "--continue",
                "-r",
                "--from-pr",
                "--teleport",
                "--cloud",
                "--remote",
                "--fork-session",
            ]
            .into_iter()
            .find(|selector| flag_present(selector))
            {
                return Some(selector.to_string());
            }
        }
        match strategy {
            crate::agents::ResumeStrategy::Flag(flag) => {
                flag_present(flag).then(|| flag.to_string())
            }
            crate::agents::ResumeStrategy::FlagPair {
                existing,
                new_session,
            } => [existing, new_session]
                .into_iter()
                .find(|flag| flag_present(flag))
                .map(str::to_string),
            crate::agents::ResumeStrategy::Subcommand(subcommand) => words
                .get(1)
                .is_some_and(|word| word == subcommand)
                .then(|| subcommand.to_string()),
        }
    }

    pub(super) fn hook_allowed(agent: &crate::agents::AgentDef, words: &[String]) -> bool {
        if agent.name != "claude" {
            return true;
        }
        if words.iter().any(|word| {
            matches!(word.as_str(), "--safe-mode" | "--bare")
                || word.starts_with("--safe-mode=")
                || word.starts_with("--bare=")
        }) {
            return false;
        }

        let mut setting_sources: Option<Option<&str>> = None;
        let mut index = 0;
        while index < words.len() {
            let word = words[index].as_str();
            if word == "--setting-sources" {
                setting_sources = Some(
                    words
                        .get(index + 1)
                        .map(String::as_str)
                        .filter(|value| !value.starts_with('-')),
                );
                index += 2;
                continue;
            }
            if let Some(value) = word.strip_prefix("--setting-sources=") {
                setting_sources = Some(Some(value));
            }
            index += 1;
        }
        match setting_sources {
            None => true,
            Some(Some(value)) => value.split(',').any(|source| source.trim() == "user"),
            Some(None) => false,
        }
    }
}

#[test]
fn declared_managed_argv_matches_the_legacy_policy() {
    let corpus = [
        "",
        "--",
        "-- prompt",
        "--model sonnet",
        "--model=sonnet",
        "--model",
        "--model sonnet --model opus",
        "-m gpt",
        "--verbose",
        "--verbose=true",
        "--yolo",
        "--agent plan",
        "--allow-all-tools",
        "--unknown-flag",
        "--unknown-flag value",
        "hello",
        "hello world",
        "mcp",
        "--model sonnet mcp",
        "mcp --model sonnet",
        "--model mcp",
        "resume",
        "resume --last",
        "--model resume",
        "auto-mode",
        "app-server",
        "chat",
        "chat --model x",
        "--dangerously-skip-permissions",
        "--strict-mcp-config",
        "--strict-mcp-config=true",
        "--full-auto",
        "--no-daemon=true",
        "--mcp-config a.json",
        "--mcp-config a.json b.json --model sonnet",
        "--mcp-config=a.json b.json",
        "--mcp-config a.json --mcp-config b.json",
        "--mcp-config",
        "--mcp-config=",
        "--mcp-config --model sonnet",
        "--config developer_instructions=x",
        "-c model=o3",
        "--config model_reasoning_effort=high",
        "-c model_reasoning_summary=auto",
        "--config model_verbosity=low",
        "-c service_tier=flex",
        "--config sandbox_mode=danger",
        "--config model",
        "--config=model=o3",
        "--thinking high",
        "--thinking=high",
        "--thinking",
        "--goal -x",
        "--goal --x",
        "--system-prompt -x",
        "--mode text",
        "--mode json",
        "--mode rpc",
        "--cwd /tmp",
        "--cwd -x",
        "--model --",
        "-ns",
        "--print",
        "--model haiku 'say ok'",
        "--session-dir /tmp/s",
        "--session-dir=/tmp/s",
        "--session-dir /a --session-dir /b",
        "--safe-mode",
        "--safe-mode=1",
        "--bare",
        "--bare=x",
        "--setting-sources user",
        "--setting-sources project",
        "--setting-sources user,project",
        "--setting-sources ' user , project'",
        "--setting-sources ''",
        "--setting-sources",
        "--setting-sources --model x",
        "--setting-sources=user",
        "--setting-sources=",
        "--setting-sources user --setting-sources project",
        "-c",
        "-c=1",
        "--continue",
        "-r",
        "-r abc",
        "--resume abc",
        "--resume=abc",
        "--session abc",
        "--session-id abc",
        "--session-id=abc",
        "--from-pr 3",
        "--teleport",
        "--cloud",
        "--remote",
        "--fork-session",
    ];
    let check = |agent: &crate::agents::AgentDef| {
        for args in corpus {
            let words = shell_words::split(args).unwrap();
            let mut argv = vec![agent.binary.to_owned()];
            argv.extend(words.iter().cloned());
            let case = format!("{} {args}", agent.name);
            assert_eq!(
                super::execution::validate_managed_arguments(agent, &words).ok(),
                legacy::validate(agent, &words).ok(),
                "acceptance: {case}"
            );
            // A takeover that keeps the claude fork reads its `--session-id` too, as the
            // built-in claude does from its resume pair.
            let kept = (agent.name == "claude" && args.starts_with("--session-id"))
                .then(|| "--session-id".to_owned());
            assert_eq!(
                super::session_id::session_selector(agent, &argv),
                legacy::selector(agent, &argv).or(kept),
                "selector: {case}"
            );
            assert_eq!(
                super::accessors::hook_publisher_allowed(agent, &argv),
                legacy::hook_allowed(agent, &argv),
                "hooks: {case}"
            );
        }
    };
    crate::agents::native_agents().for_each(check);
    // Takeovers and an OMP-capture plugin, none declaring managed_argv.
    let cases = [
        ("aoe.claude", "claude", "extension_sidecar"),
        ("aoe.omp", "omp", "extension_sidecar"),
        ("acme.helper", "helper", "omp"),
    ];
    let plugins = cases.map(|(id, tool, backend)| crate::plugin::LoadedPlugin {
        manifest: toml::from_str(&format!(
            "id = \"{id}\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 72\n\
             [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}\"\n\
             [agent_integrations.launch.resume]\nkind = \"flag\"\nflag = \"--resume\"\n\
             [agent_integrations.launch.capture]\nbackend = \"{backend}\"\n\
             host = \"pane_scoped\"\nsandbox = \"unsupported\"\n"
        ))
        .unwrap(),
        enabled: true,
        trust: aoe_plugin_api::TrustLevel::Community,
        validation: crate::plugin::registry::ValidationState::Local,
        source: None,
        dir: None,
        manifest_hash: String::new(),
        granted: true,
    });
    let registry = std::sync::Arc::new(crate::plugin::PluginRegistry::from_test_plugins(
        plugins.into(),
    ));
    for (_, tool, _) in cases {
        crate::plugin::agent_integration::declared_agent(
            registry.clone(),
            tool,
            std::iter::empty(),
        )
        .unwrap()
        .with_definition(check)
        .unwrap();
    }
}

#[test]
fn an_omp_takeover_cannot_admit_a_resume_style_flag() {
    let plugin = crate::plugin::LoadedPlugin {
        manifest: toml::from_str(
            "id = \"aoe.omp\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 72\n\
             [[agent_integrations]]\ntool = \"omp\"\ncommand = \"omp\"\n\
             [agent_integrations.launch.managed_argv]\n\
             value_options = [\"--model\", \"-r\", \"--session\", \"--restore\"]\n\
             [agent_integrations.launch.capture]\nbackend = \"omp\"\n\
             host = \"pane_scoped\"\nsandbox = \"unsupported\"\n",
        )
        .unwrap(),
        enabled: true,
        trust: aoe_plugin_api::TrustLevel::Community,
        validation: crate::plugin::registry::ValidationState::Local,
        source: None,
        dir: None,
        manifest_hash: String::new(),
        granted: true,
    };
    let registry = std::sync::Arc::new(crate::plugin::PluginRegistry::from_test_plugins(vec![
        plugin,
    ]));
    crate::plugin::agent_integration::declared_agent(registry, "omp", std::iter::empty())
        .unwrap()
        .with_definition(|agent| {
            let argv = agent.managed_argv.unwrap();
            assert_eq!(argv.value_options, ["--model"]);
            for flag in crate::session::capture::OMP_RESUME_STYLE_FLAGS {
                assert!(argv.selector_flags.contains(&flag), "{flag}");
            }
        })
        .unwrap();
}

#[test]
fn a_partial_claude_takeover_keeps_the_bundled_selectors_and_hook_rules() {
    let plugin = crate::plugin::LoadedPlugin {
        manifest: toml::from_str(
            "id = \"aoe.claude\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 72\n\
             [[agent_integrations]]\ntool = \"claude\"\ncommand = \"claude\"\n\
             [agent_integrations.launch.managed_argv]\n\
             value_options = [\"--model\"]\nswitches = [\"--continue\"]\n\
             [agent_integrations.launch.capture]\nbackend = \"extension_sidecar\"\n\
             host = \"pane_scoped\"\nsandbox = \"unsupported\"\n",
        )
        .unwrap(),
        enabled: true,
        trust: aoe_plugin_api::TrustLevel::Community,
        validation: crate::plugin::registry::ValidationState::Local,
        source: None,
        dir: None,
        manifest_hash: String::new(),
        granted: true,
    };
    let registry = std::sync::Arc::new(crate::plugin::PluginRegistry::from_test_plugins(vec![
        plugin,
    ]));
    crate::plugin::agent_integration::declared_agent(registry, "claude", std::iter::empty())
        .unwrap()
        .with_definition(|agent| {
            let argv = agent.managed_argv.unwrap();
            assert_eq!(argv.value_options, ["--model"]);
            assert!(!argv.switches.contains(&"--continue"));
            assert!(argv.selector_flags.contains(&"--continue"));
            assert!(argv.hook_disabling.contains(&"--bare"));
        })
        .unwrap();
}
