//! Every on-disk location AoE may have written hooks to, shared by uninstall
//! and the hook-rewrite migrations.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::codex::{codex_group_aoe_flags, CODEX_HOOK_EVENT_NAMES};
use super::command::{is_aoe_hook_command, json_command_is_aoe};
use super::config_io::same_destination;
use super::json_settings::named_group_has_aoe_entry;
use super::{agent_settings_path_in, codex_hooks_json_path_in};
use crate::agents::{HookFormat, SidecarFormat};

#[derive(Clone, Copy, Debug)]
pub(crate) enum HookTargetKind {
    /// `hooks.<event>[].hooks[].command` JSON (Claude, Gemini, Qwen, ...).
    JsonSettings,
    /// A plugin-declared file holding AoE's hooks in its top-level `aoe` group.
    JsonNamedGroups,
    /// Legacy Codex `config.toml`; only the v018 cleanup migration builds it.
    CodexToml,
    /// Codex `hooks.json`, located through `CODEX_HOME`.
    CodexJson,
    /// A format installed through the agent's `SidecarHooks` functions.
    Sidecar(&'static crate::agents::SidecarHooks),
}

#[derive(Debug)]
pub(crate) struct HookTarget {
    pub agent_name: String,
    pub kind: HookTargetKind,
    pub path: PathBuf,
    /// Default events: migrations repair canonical files, not profile status maps.
    pub events: Vec<crate::agents::ResolvedHookEvent>,
}

/// Targets reachable from this process: each agent's home default plus paths
/// overridden by the global or a profile `environment`.
pub(crate) fn iter_hook_targets() -> Vec<HookTarget> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut targets = iter_all_hook_targets_in(&home, &collect_env_lists_from_session());
    match crate::session::list_profiles() {
        Ok(profiles) => {
            for profile in profiles {
                let config =
                    crate::session::config::profile_config::resolve_config_or_warn(&profile);
                let home = agent_home(&home, &config.environment);
                for tool in config.session.agent_config_dir.keys() {
                    let detect_as = config
                        .session
                        .agent_detect_as
                        .get(tool)
                        .map(String::as_str)
                        .unwrap_or("");
                    let Some(root) = config.session.agent_config_dir_for(tool, &home) else {
                        continue;
                    };
                    // A declaration outranks the built-in its command names, as at launch.
                    let command = config.session.launch_command_for(tool);
                    if let Some(declared) =
                        crate::session::host_hook_declared_agent(tool, &command, &config.session)
                    {
                        declared.with_definition(|agent| {
                            push_relocated_target(&mut targets, agent, root, &config)
                        });
                        continue;
                    }
                    // The native identity still owns its file while a plugin takes the listing.
                    if let Some(agent) =
                        crate::session::resolved_agent_for(&profile, tool, detect_as)
                            .or_else(|| crate::agents::native_definition(tool))
                            .or_else(|| {
                                crate::agents::native_definition(
                                    &crate::tmux::status_rules::effective_detect_as(
                                        &profile, tool, detect_as,
                                    ),
                                )
                            })
                    {
                        if agent.hook_config.is_some() {
                            push_relocated_target(&mut targets, agent, root, &config);
                        } else if let Some(sidecar) = agent.sidecar_hooks.as_ref() {
                            let relative: PathBuf = Path::new(sidecar.host_config_subpath)
                                .components()
                                .skip(1)
                                .collect();
                            let path = root.join(relative);
                            if !targets.iter().any(|target| {
                                matches!(target.kind, HookTargetKind::Sidecar(_))
                                    && target.path == path
                            }) {
                                let events =
                                    crate::agents::resolved_sidecar_hook_events(agent, &config)
                                        .unwrap_or_default();
                                targets.push(HookTarget {
                                    agent_name: agent.name.to_string(),
                                    kind: HookTargetKind::Sidecar(sidecar),
                                    path,
                                    events,
                                });
                            }
                        }
                    }
                }
                let instances = match crate::session::Storage::new_unwatched(&profile)
                    .and_then(|storage| storage.load())
                {
                    Ok(instances) => instances,
                    Err(error) => {
                        tracing::warn!(target: "hooks", %profile, %error, "Failed to read conversation hook targets");
                        continue;
                    }
                };
                for instance in instances {
                    let bindings = [
                        instance
                            .agent_session_binding
                            .as_ref()
                            .and_then(|binding| binding.execution.as_ref()),
                        instance
                            .resume_binding
                            .as_ref()
                            .and_then(|binding| binding.execution.as_ref()),
                        instance
                            .acp_store_binding
                            .as_ref()
                            .and_then(|binding| binding.execution.as_ref()),
                        instance
                            .active_execution
                            .as_ref()
                            .map(|active| &active.binding),
                    ];
                    let prior_bindings = instance
                        .prior_tool_session_ids
                        .values()
                        .flat_map(|prior| {
                            [
                                prior.agent_session_binding.as_ref(),
                                prior.acp_store_binding.as_deref(),
                            ]
                        })
                        .filter_map(|binding| binding?.execution.as_ref());
                    for binding in bindings.into_iter().flatten().chain(prior_bindings) {
                        if binding.filesystem != "host" {
                            continue;
                        }
                        let mut push = |agent: &crate::agents::AgentDef| {
                            for root in binding.stores.iter().filter(|_| agent.hooks_follow_store())
                            {
                                push_relocated_target(
                                    &mut targets,
                                    agent,
                                    root.clone(),
                                    &crate::session::config::Config::default(),
                                );
                            }
                        };
                        // A takeover may declare another file than the built-in, and either
                        // may have written its hooks into this store.
                        let agent = crate::session::capture::store::native_name(&binding.agent);
                        if let Some(declared) = crate::plugin::agent_integration::declared_agent(
                            crate::plugin::registry(),
                            agent,
                            std::iter::empty(),
                        ) {
                            declared.with_definition(|definition| push(definition));
                        }
                        if let Some(definition) = crate::agents::native_definition(agent) {
                            push(definition);
                        }
                    }
                }
            }
        }
        Err(error) => {
            tracing::warn!(target: "hooks", %error, "Failed to list conversation hook profiles")
        }
    }
    targets
}

/// Built-in agents only. The versioned hook-rewrite migrations run once with the
/// lenient writer, so they must never see a plugin's files.
pub(crate) fn iter_hook_targets_in(home: &Path, env_lists: &[Vec<String>]) -> Vec<HookTarget> {
    builtin_hook_targets_in(home, env_lists, &crate::session::config::Config::default())
}

/// Built-in and plugin-declared targets, for status, consent and uninstall.
pub(crate) fn iter_all_hook_targets_in(home: &Path, env_lists: &[Vec<String>]) -> Vec<HookTarget> {
    let defaults = crate::session::config::Config::default();
    let mut out = builtin_hook_targets_in(home, env_lists, &defaults);
    // Declarations of plugins that are active now; hooks written by one that
    // has since been removed stay until the plugin is back.
    let registry = crate::plugin::registry();
    for tool in crate::plugin::agent_integration::hook_declaring_tools(&registry) {
        let Some(declared) = crate::plugin::agent_integration::declared_agent(
            registry.clone(),
            &tool,
            std::iter::empty(),
        ) else {
            continue;
        };
        declared.with_definition(|agent| {
            push_hook_config_targets(&mut out, agent, home, env_lists, &defaults)
        });
    }
    out
}

/// Whether `path` is a built-in agent other than `agent_name`'s own settings file,
/// at its default, environment or `session.agent_config_dir` location, which no
/// plugin declaration may take over.
pub(crate) fn is_other_builtin_hook_path(
    path: &Path,
    agent_name: &str,
    home: &Path,
    host_env: &[String],
    session: &crate::session::config::SessionConfig,
) -> bool {
    let relocated = crate::agents::native_agents()
        .filter(|agent| agent.name != agent_name)
        .filter_map(|agent| {
            if let Some(sidecar) = agent.sidecar_hooks.as_ref() {
                return Some(crate::session::sidecar_host_config_path_for(
                    agent.name, agent, sidecar, home, session, host_env,
                ));
            }
            let leaf = Path::new(agent.hook_config.as_ref()?.settings_rel_path).file_name()?;
            Some(session.agent_config_dir_for(agent.name, home)?.join(leaf))
        });
    builtin_hook_targets_in(
        home,
        &[host_env.to_vec()],
        &crate::session::config::Config::default(),
    )
    .into_iter()
    .filter(|target| target.agent_name != agent_name)
    .map(|target| target.path)
    .chain(relocated)
    .any(|builtin| same_destination(&builtin, path))
}

/// The HOME an agent launched with `env` sees: the list's own, else AoE's.
fn agent_home(home: &Path, env: &[String]) -> PathBuf {
    crate::session::environment::resolve_host_environment_value(env, "HOME")
        .filter(|own| !own.is_empty())
        .map_or_else(|| home.to_path_buf(), PathBuf::from)
}

fn builtin_hook_targets_in(
    home: &Path,
    env_lists: &[Vec<String>],
    defaults: &crate::session::config::Config,
) -> Vec<HookTarget> {
    let mut out = Vec::new();
    for agent in crate::agents::native_agents() {
        push_hook_config_targets(&mut out, agent, home, env_lists, defaults);
        if let Some(sidecar) = agent.sidecar_hooks.as_ref() {
            for path in paths_per_env(env_lists, |env| {
                agent_home(home, env).join(sidecar.host_config_subpath)
            }) {
                out.push(HookTarget {
                    agent_name: agent.name.to_string(),
                    kind: HookTargetKind::Sidecar(sidecar),
                    path,
                    events: crate::agents::resolved_sidecar_hook_events(agent, defaults)
                        .unwrap_or_default(),
                });
            }
        }
    }
    out
}

/// A settings file relocated by `session.agent_config_dir` or a recorded store.
fn push_relocated_target(
    targets: &mut Vec<HookTarget>,
    agent: &crate::agents::AgentDef,
    root: PathBuf,
    config: &crate::session::config::Config,
) {
    let Some(hook_cfg) = agent.hook_config.as_ref() else {
        return;
    };
    let Some(file) = Path::new(hook_cfg.settings_rel_path).file_name() else {
        return;
    };
    let path = root.join(file);
    let kind = hook_file_kind(hook_cfg.format);
    if is_listed(targets, kind, &path) {
        return;
    }
    let events = crate::agents::resolved_hook_events(agent, config).unwrap_or_default();
    targets.push(HookTarget {
        agent_name: agent.name.to_string(),
        kind,
        path,
        events,
    });
}

fn hook_file_kind(format: HookFormat) -> HookTargetKind {
    match format {
        HookFormat::JsonSettings => HookTargetKind::JsonSettings,
        HookFormat::CodexJson => HookTargetKind::CodexJson,
        HookFormat::JsonNamedGroups => HookTargetKind::JsonNamedGroups,
    }
}

/// One target per file and layout: two layouts sharing a file each need their own cleanup.
fn is_listed(targets: &[HookTarget], kind: HookTargetKind, path: &Path) -> bool {
    targets.iter().any(|target| {
        target.path == path && std::mem::discriminant(&target.kind) == std::mem::discriminant(&kind)
    })
}

/// What `resolve` gives without an environment list and with each one, once per path.
fn paths_per_env(
    env_lists: &[Vec<String>],
    resolve: impl Fn(&[String]) -> PathBuf,
) -> Vec<PathBuf> {
    let mut paths = vec![resolve(&[])];
    for env in env_lists {
        let path = resolve(env);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

fn push_hook_config_targets(
    out: &mut Vec<HookTarget>,
    agent: &crate::agents::AgentDef,
    home: &Path,
    env_lists: &[Vec<String>],
    defaults: &crate::session::config::Config,
) {
    let Some(hook_cfg) = agent.hook_config.as_ref() else {
        return;
    };
    let resolve = |env: &[String]| {
        let home = agent_home(home, env);
        match hook_cfg.format {
            HookFormat::JsonSettings | HookFormat::JsonNamedGroups => {
                agent_settings_path_in(&home, hook_cfg, env)
            }
            HookFormat::CodexJson => codex_hooks_json_path_in(&home, env),
        }
    };
    let kind = hook_file_kind(hook_cfg.format);
    for path in paths_per_env(env_lists, resolve) {
        if is_listed(out, kind, &path) {
            continue;
        }
        out.push(HookTarget {
            agent_name: agent.name.to_string(),
            kind,
            path,
            events: crate::agents::resolved_hook_events(agent, defaults).unwrap_or_default(),
        });
    }
}

/// The global and per-profile `environment` lists. A missing config is silent;
/// a malformed one warns through `load_or_warn`.
pub(super) fn collect_env_lists_from_session() -> Vec<Vec<String>> {
    let mut out = vec![crate::session::config::Config::load_or_warn().environment];
    match crate::session::list_profiles() {
        Ok(profiles) => out.extend(profiles.iter().map(|p| {
            crate::session::config::profile_config::resolve_config_or_warn(p).environment
        })),
        Err(e) => tracing::warn!(target: "hooks", "Failed to list profiles: {}", e),
    }
    out
}

/// Whether the target holds an AoE hook. Migrations check this first because
/// installers create missing files and must not restore uninstalled hooks.
pub(crate) fn has_aoe_marker(target: &HookTarget) -> bool {
    let Ok(content) = std::fs::read_to_string(&target.path) else {
        return false;
    };
    match target.kind {
        HookTargetKind::JsonSettings | HookTargetKind::CodexJson => json_hook_entries(&content)
            .any(|group| {
                group
                    .get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|hooks| hooks.iter().any(json_command_is_aoe))
            }),
        HookTargetKind::JsonNamedGroups => named_group_has_aoe_entry(&content),
        HookTargetKind::CodexToml => codex_config_has_aoe_marker(&content),
        HookTargetKind::Sidecar(sidecar) => match sidecar.format {
            SidecarFormat::KimiToml => toml::from_str::<toml::Value>(&content).is_ok_and(|value| {
                value
                    .get("hooks")
                    .and_then(toml::Value::as_array)
                    .is_some_and(|hooks| {
                        hooks.iter().any(|hook| {
                            hook.get("command")
                                .and_then(toml::Value::as_str)
                                .is_some_and(is_aoe_hook_command)
                        })
                    })
            }),
            SidecarFormat::HermesYaml => hermes_config_has_aoe_marker(&content),
            SidecarFormat::KiroJson => json_hook_entries(&content).any(|e| json_command_is_aoe(&e)),
        },
    }
}

/// Entries of every `hooks.<event>` array in a JSON document.
fn json_hook_entries(content: &str) -> impl Iterator<Item = Value> {
    serde_json::from_str::<Value>(content)
        .ok()
        .and_then(|mut v| v.get_mut("hooks").map(Value::take))
        .and_then(|hooks| match hooks {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .into_iter()
        .flat_map(|map| map.into_iter())
        .filter_map(|(_, entries)| match entries {
            Value::Array(entries) => Some(entries),
            _ => None,
        })
        .flatten()
}

fn codex_config_has_aoe_marker(content: &str) -> bool {
    let Ok(doc) = content.parse::<toml_edit::DocumentMut>() else {
        return false;
    };
    let Some(hooks) = doc.as_table().get("hooks").and_then(|h| h.as_table_like()) else {
        return false;
    };
    let group_has_aoe =
        |group: &dyn toml_edit::TableLike| codex_group_aoe_flags(group).contains(&true);
    CODEX_HOOK_EVENT_NAMES
        .iter()
        .filter_map(|name| hooks.get(name))
        .any(|item| {
            if let Some(groups) = item.as_array_of_tables() {
                groups.iter().any(|g| group_has_aoe(g))
            } else {
                item.as_array().is_some_and(|groups| {
                    groups
                        .iter()
                        .filter_map(toml_edit::Value::as_inline_table)
                        .any(|g| group_has_aoe(g))
                })
            }
        })
}

fn hermes_config_has_aoe_marker(content: &str) -> bool {
    if content.trim().is_empty() {
        return false;
    }
    let Ok(value) = serde_saphyr::from_str_with_options::<Value>(content, crate::yaml::options())
    else {
        return false;
    };
    value
        .get("hooks")
        .and_then(Value::as_object)
        .is_some_and(|hooks| {
            hooks
                .values()
                .filter_map(Value::as_array)
                .flatten()
                .any(|entry| {
                    entry
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(is_aoe_hook_command)
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support::EnvGuard;
    use tempfile::TempDir;

    // The bundled Claude fallback is a native hook target, and its settings file
    // stays protected from other declarations even after a plugin takes `claude` over.
    #[test]
    #[serial_test::serial(shell_env)]
    fn the_bundled_claude_fallback_stays_a_protected_hook_target() {
        let app = TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        crate::session::test_support::install_agent_plugin(
            "aoe.claude",
            "id = \"aoe.claude\"\nname = \"Claude\"\nversion = \"2.0.0\"\n\
             api_version = 28\n[[agent_integrations]]\ntool = \"claude\"\n\
             command = \"claude-next\"\n[agent_integrations.launch]\noneshot_flag = \"-p\"\n",
        );
        assert!(crate::agents::get_agent("claude").is_none());

        let home = TempDir::new().unwrap();
        let targets = builtin_hook_targets_in(
            home.path(),
            &[Vec::new()],
            &crate::session::config::Config::default(),
        );
        let claude: Vec<_> = targets
            .iter()
            .filter(|target| target.agent_name == "claude")
            .collect();
        assert_eq!(claude.len(), 1);
        assert!(matches!(claude[0].kind, HookTargetKind::JsonSettings));
        assert_eq!(claude[0].path, home.path().join(".claude/settings.json"));
        assert!(!claude[0].events.is_empty());
        assert!(is_other_builtin_hook_path(
            &home.path().join(".claude/settings.json"),
            "example",
            home.path(),
            &[],
            &Default::default(),
        ));
    }

    /// Launch writes hooks under the HOME a profile's `environment` sets, so uninstall looks there.
    #[test]
    #[serial_test::serial(shell_env)]
    fn a_profiles_own_home_is_searched_for_every_hook_layout() {
        let app = TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR", "CODEX_HOME"]);
        let own = app.path().join("profile-home");
        std::fs::write(
            crate::session::get_profile_dir("own-home")
                .unwrap()
                .join("config.toml"),
            format!("environment = [\"HOME={}\"]\n", own.display()),
        )
        .unwrap();

        let targets = iter_hook_targets();
        let sidecar = crate::agents::native_agents()
            .find_map(|agent| agent.sidecar_hooks.as_ref())
            .expect("a built-in agent with a sidecar file");
        for file in [
            ".claude/settings.json",
            ".codex/hooks.json",
            sidecar.host_config_subpath,
        ] {
            let found = |home: &Path| targets.iter().any(|t| t.path == home.join(file));
            assert!(found(&own), "{file} under the profile's HOME");
            assert!(found(&dirs::home_dir().unwrap()), "{file} under AoE's HOME");
        }
    }

    #[test]
    #[serial_test::serial(shell_env)]
    fn plugin_declared_hooks_are_listed_and_consented() {
        let app = TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let _env = EnvGuard::unset(&["EXAMPLE_CONFIG_DIR"]);
        let manifest =
            "id = \"acme.declared-hooks\"\nname = \"Declared hooks\"\nversion = \"1.0.0\"\n\
            api_version = 28\n[[agent_integrations]]\ntool = \"example-helper\"\n\
            command = \"example-helper\"\n\
            [agent_integrations.launch.container_env]\nEXAMPLE_CONFIG_DIR = \"/opt/example\"\n\
            [agent_integrations.hooks]\nsettings_rel_path = \".example/settings.json\"\n\
            config_dir_env_var = \"EXAMPLE_CONFIG_DIR\"\nformat = \"json_settings\"\n\
            [[agent_integrations.hooks.events]]\nevent = \"Stop\"\nstatus = \"idle\"\n\
            [agent_integrations.trust]\nfile = \".example.json\"\n\
            location = \"config_dir_or_home\"\npointer = \"/projects/{path}/trusted\"\n\
            value = true\nsandbox = \"always\"\n";
        crate::session::test_support::install_agent_plugin("acme.declared-hooks", manifest);

        let home = TempDir::new().unwrap();
        let target = iter_all_hook_targets_in(home.path(), &[])
            .into_iter()
            .find(|target| target.agent_name == "example-helper")
            .expect("declared agent is a hook target");
        assert!(matches!(target.kind, HookTargetKind::JsonSettings));
        assert_eq!(target.path, home.path().join(".example/settings.json"));
        assert_eq!(target.events.len(), 1);

        let lines = crate::plugin::agent_integration::consent_lines(
            "acme.example",
            &aoe_plugin_api::PluginManifest::from_toml_str(manifest)
                .unwrap()
                .agent_integrations[0],
        )
        .join("\n");
        assert!(lines.contains("~/.example/settings.json or $EXAMPLE_CONFIG_DIR/settings.json"));
        assert!(lines.contains("/projects/{path}/trusted = true into ~/.example.json"));
        assert!(lines.contains("kept on uninstall"));

        // Migrations see built-in agents only.
        assert!(iter_hook_targets_in(home.path(), &[])
            .iter()
            .all(|target| target.agent_name != "example-helper"));

        // A profile's relocated config directory is found too.
        let relocated = home.path().join("relocated");
        let profile_dir = crate::session::get_profile_dir("declared-profile").unwrap();
        std::fs::write(
            profile_dir.join("config.toml"),
            format!(
                "[session.agent_config_dir]\nexample-helper = \"{}\"\n",
                relocated.display()
            ),
        )
        .unwrap();
        let relocated_kind = || {
            iter_hook_targets()
                .into_iter()
                .find(|target| {
                    target.agent_name == "example-helper"
                        && target.path == relocated.join("settings.json")
                })
                .map(|target| target.kind)
        };
        assert!(matches!(
            relocated_kind(),
            Some(HookTargetKind::JsonSettings)
        ));
        // A recorded store holds the declaration's own hooks file, never Claude's.
        let recorded = home.path().join("recorded");
        let structured = home.path().join("structured");
        crate::session::test_support::install_agent_plugin(
            "acme.declared-hooks",
            &format!(
                "{}[agent_integrations.store]\nconfig_dir_env = \"EXAMPLE_CONFIG_DIR\"\n\
                 default_dir = \".example\"\n",
                manifest
                    .replace("api_version = 28", "api_version = 76")
                    .replace(".example/settings.json", ".example/example-hooks.json")
            ),
        );
        let mut instance = crate::session::Instance::new("recorded", "/tmp/x");
        instance.tool = "example-helper".into();
        let binding = |store: &Path| {
            serde_json::from_value(serde_json::json!({
                "session_id": "sid",
                "provenance": "observed",
                "execution": {
                    "agent": "example-helper",
                    "stores": [store],
                    "configuration": [],
                    "cwd": "/tmp/x",
                    "cwd_filesystem": "host",
                    "filesystem": "host",
                },
            }))
            .unwrap()
        };
        instance.agent_session_binding = Some(binding(&recorded));
        instance.acp_store_binding = Some(Box::new(binding(&structured)));
        crate::session::Storage::new_unwatched("declared-profile")
            .unwrap()
            .update(|rows, _| {
                rows.push(instance);
                Ok(())
            })
            .unwrap();
        assert!(iter_hook_targets()
            .iter()
            .any(|target| target.path == structured.join("example-hooks.json")));
        let in_store: Vec<_> = iter_hook_targets()
            .into_iter()
            .filter(|target| target.path.starts_with(&recorded))
            .collect();
        assert_eq!(in_store.len(), 1);
        assert_eq!(in_store[0].path, recorded.join("example-hooks.json"));
        assert_eq!(in_store[0].agent_name, "example-helper");
        assert_eq!(in_store[0].events.len(), 1);

        // There a named-group declaration keeps its layout, so uninstall finds its hooks.
        crate::session::test_support::install_agent_plugin(
            "acme.declared-hooks",
            &manifest
                .replace("api_version = 28", "api_version = 58")
                .replace("json_settings", "json_named_groups"),
        );
        assert!(matches!(
            relocated_kind(),
            Some(HookTargetKind::JsonNamedGroups)
        ));
    }

    /// A launch under the takeover writes its declared file, one under the bundled fallback
    /// writes `settings.json`, and both may have run on the same recorded store.
    #[test]
    #[serial_test::serial(shell_env)]
    fn a_takeovers_own_hooks_file_is_found_in_a_recorded_store() {
        let app = TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        crate::session::test_support::install_agent_plugin(
            "aoe.claude",
            "id = \"aoe.claude\"\nname = \"Claude\"\nversion = \"2.0.0\"\n\
             api_version = 75\n[[agent_integrations]]\ntool = \"claude\"\n\
             command = \"claude-next\"\n\
             [agent_integrations.launch.container_env]\nCLAUDE_CONFIG_DIR = \"/root/.claude\"\n\
             [agent_integrations.store]\nconfig_dir_env = \"CLAUDE_CONFIG_DIR\"\n\
             default_dir = \".claude\"\n\
             [agent_integrations.hooks]\nsettings_rel_path = \".claude/settings.local.json\"\n\
             config_dir_env_var = \"CLAUDE_CONFIG_DIR\"\nformat = \"json_settings\"\n\
             [[agent_integrations.hooks.events]]\nevent = \"Stop\"\nstatus = \"idle\"\n",
        );
        let recorded = app.path().join("recorded");
        let mut instance = crate::session::Instance::new("recorded", "/tmp/x");
        instance.tool = "claude".into();
        instance.agent_session_binding = Some(
            serde_json::from_value(serde_json::json!({
                "session_id": "sid", "provenance": "observed",
                "execution": {
                    "agent": "claude", "stores": [recorded], "configuration": [],
                    "cwd": "/tmp/x", "cwd_filesystem": "host", "filesystem": "host",
                },
            }))
            .unwrap(),
        );
        crate::session::get_profile_dir("takeover").unwrap();
        crate::session::Storage::new_unwatched("takeover")
            .unwrap()
            .update(|rows, _| {
                rows.push(instance);
                Ok(())
            })
            .unwrap();
        let targets = iter_hook_targets();
        for file in ["settings.local.json", "settings.json"] {
            assert!(
                targets.iter().any(|t| t.path == recorded.join(file)),
                "{file}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(shell_env)]
    fn builtin_hook_ownership_follows_symlinks() {
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR", "CODEX_HOME"]);
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(home.join(".claude"), home.join(".example")).unwrap();
        let dotfiles = home.join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::os::unix::fs::symlink(&dotfiles, home.join(".mine")).unwrap();
        let owned = |path: &str, agent: &str| {
            is_other_builtin_hook_path(&home.join(path), agent, home, &[], &Default::default())
        };

        // An alias of another agent's directory is that agent's file, existing or not.
        assert!(owned(".example/settings.json", "example"));
        std::fs::write(home.join(".claude/settings.json"), "{}").unwrap();
        assert!(owned(".example/settings.json", "example"));
        // A symlinked dotfile that lands elsewhere stays the plugin's own, as does the built-in itself.
        assert!(!owned(".mine/settings.json", "example"));
        assert!(!owned(".claude/settings.json", "claude"));
        assert!(!owned(".example/settings.json", "claude"));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(shell_env)]
    fn builtin_hook_ownership_follows_dangling_symlinks() {
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR", "CODEX_HOME"]);
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".mine")).unwrap();
        std::fs::create_dir_all(home.join(".rel")).unwrap();
        std::fs::create_dir_all(home.join("dotfiles")).unwrap();
        // Claude's settings file does not exist yet, so every link here dangles.
        std::os::unix::fs::symlink(
            home.join(".claude/settings.json"),
            home.join(".mine/settings.json"),
        )
        .unwrap();
        std::os::unix::fs::symlink("../.claude/settings.json", home.join(".rel/settings.json"))
            .unwrap();
        std::os::unix::fs::symlink(
            home.join(".mine/settings.json"),
            home.join("dotfiles/chain.json"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            home.join("dotfiles/missing.json"),
            home.join(".mine/own.json"),
        )
        .unwrap();
        let owned = |path: &str| {
            is_other_builtin_hook_path(&home.join(path), "example", home, &[], &Default::default())
        };

        assert!(owned(".mine/settings.json"));
        assert!(owned(".rel/settings.json"));
        assert!(owned("dotfiles/chain.json"), "a chain of links is followed");
        assert!(
            !owned(".mine/own.json"),
            "a link to the plugin's own file stays allowed"
        );
    }

    #[test]
    #[serial_test::serial(shell_env)]
    fn builtin_hook_ownership_covers_relocated_settings() {
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR", "CODEX_HOME"]);
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let mut session = crate::session::config::SessionConfig::default();
        session.agent_config_dir.insert(
            "claude".into(),
            home.join("shared").to_string_lossy().into_owned(),
        );
        session
            .agent_config_dir
            .insert("kiro".into(), "~/kiro-work".into());
        let env = [format!(
            "CURSOR_CONFIG_DIR={}",
            home.join("cursor-work").display()
        )];
        let owned = |path: &str, agent: &str| {
            is_other_builtin_hook_path(&home.join(path), agent, home, &env, &session)
        };

        assert!(owned("shared/settings.json", "example"));
        assert!(!owned("shared/settings.json", "claude"), "its own file");
        assert!(!owned("elsewhere/settings.json", "example"));
        assert!(
            owned(".claude/settings.json", "example"),
            "defaults still count"
        );
        // Sidecar agents move the same two ways.
        let kiro = Path::new(crate::hooks::KIRO_HOOKS_AGENT_FILE);
        let kiro = Path::new("kiro-work").join(kiro.strip_prefix(".kiro").unwrap());
        assert!(owned(kiro.to_str().unwrap(), "example"));
        assert!(owned("cursor-work/hooks.json", "example"));
        assert!(!owned("cursor-work/hooks.json", "cursor"), "its own file");
        assert!(!owned("cursor-work/other.json", "example"));
        assert!(owned(".cursor/hooks.json", "example"));
        // Nothing here exists yet, so a volume that ignores case cannot reveal the owner.
        assert!(owned(".CLAUDE/settings.json", "example"));
        assert!(owned("Cursor-Work/Hooks.json", "example"));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(shell_env)]
    fn builtin_hook_ownership_sees_an_alias_above_missing_directories() {
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR", "CODEX_HOME"]);
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        // `.claude` does not exist, so only the alias can reveal the owner.
        std::os::unix::fs::symlink(home, home.join("alias")).unwrap();

        assert!(is_other_builtin_hook_path(
            &home.join("alias/.claude/settings.json"),
            "example",
            home,
            &[],
            &Default::default()
        ));
        assert!(!is_other_builtin_hook_path(
            &home.join("alias/.example/settings.json"),
            "example",
            home,
            &[],
            &Default::default()
        ));
        // A `..` in the missing part cancels it, as `create_dir_all` would.
        assert!(is_other_builtin_hook_path(
            &home.join("alias/nonexistent/../.claude/settings.json"),
            "example",
            home,
            &[],
            &Default::default()
        ));
        assert!(!is_other_builtin_hook_path(
            &home.join("alias/.claude/../.example/settings.json"),
            "example",
            home,
            &[],
            &Default::default()
        ));
    }
}
