use std::collections::BTreeSet;
use std::path::Path;

pub use aoe_daemon_client::McpToggles;

use super::tool_policy::{McpToolTarget, McpToolToggles, ServerToolPolicy};

/// Set or clear one switch of a layer: the server's when `target` is `None`.
pub fn set_switch(
    servers: &mut McpToggles,
    tools: &mut McpToolToggles,
    key: &str,
    target: Option<&McpToolTarget>,
    enabled: Option<bool>,
) {
    match (target, enabled) {
        (Some(McpToolTarget::All), _) => {
            servers.remove(key);
            tools.servers.remove(key);
        }
        (Some(target), _) => tools.set(key, target, enabled),
        (None, Some(enabled)) => {
            servers.insert(key.to_string(), enabled);
        }
        (None, None) => {
            servers.remove(key);
        }
    }
}

pub fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleLayer {
    Session,
    Project,
    Profile,
    Global,
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToggleDecision {
    pub enabled: bool,
    pub decided_by: ToggleLayer,
}

pub struct ToggleLayers<'a> {
    pub session: &'a McpToggles,
    pub project: &'a McpToggles,
    pub profile: &'a McpToggles,
    pub global: &'a McpToggles,
}

impl<'a> ToggleLayers<'a> {
    fn in_order(&self) -> [(ToggleLayer, &'a McpToggles); 4] {
        [
            (ToggleLayer::Session, self.session),
            (ToggleLayer::Project, self.project),
            (ToggleLayer::Profile, self.profile),
            (ToggleLayer::Global, self.global),
        ]
    }
}

pub fn decide(key: &str, layers: &ToggleLayers) -> ToggleDecision {
    decide_among(key, layers.in_order())
}

pub fn decide_above(key: &str, layers: &ToggleLayers, own: ToggleLayer) -> Option<ToggleDecision> {
    if matches!(own, ToggleLayer::Global | ToggleLayer::Default) {
        return None;
    }
    let wider = layers
        .in_order()
        .into_iter()
        .skip_while(|(layer, _)| *layer != own)
        .skip(1);
    Some(decide_among(key, wider))
}

fn decide_among<'a>(
    key: &str,
    layers: impl IntoIterator<Item = (ToggleLayer, &'a McpToggles)>,
) -> ToggleDecision {
    layers
        .into_iter()
        .find_map(|(layer, toggles)| {
            toggles.get(key).map(|&enabled| ToggleDecision {
                enabled,
                decided_by: layer,
            })
        })
        .unwrap_or(ToggleDecision {
            enabled: true,
            decided_by: ToggleLayer::Default,
        })
}

/// One config file's server and tool switches.
pub type McpLayer = (McpToggles, McpToolToggles);

/// The global and profile switches, and whether both could be read.
pub fn resolved_global_and_profile_toggles(profile: Option<&str>) -> (McpLayer, McpLayer, bool) {
    let mut readable = true;
    let mut read = |layer: &str, loaded: anyhow::Result<McpLayer>| {
        loaded.unwrap_or_else(|e| {
            readable = false;
            tracing::warn!(target: "acp.mcp", %layer, error = %e, "failed to load MCP toggles; undecided servers stay off");
            McpLayer::default()
        })
    };
    let global = read("global", crate::session::Config::load_mcp_layer());
    let profile = profile
        .map(|name| {
            read(
                "profile",
                crate::session::config::profile_config::load_profile_mcp_layer(name),
            )
        })
        .unwrap_or_default();
    (global, profile, readable)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnedToggleLayers {
    pub session: McpToggles,
    pub project: McpToggles,
    pub profile: McpToggles,
    pub global: McpToggles,
    /// Tool switches, Session first.
    pub tools: [McpToolToggles; 4],
    pub unreadable: bool,
}

impl OwnedToggleLayers {
    pub fn with_session_tools(mut self, tools: &McpToolToggles) -> Self {
        self.tools[0] = tools.clone();
        self
    }

    pub fn own_tools(&self, layer: ToggleLayer) -> &McpToolToggles {
        &self.tools[match layer {
            ToggleLayer::Session => 0,
            ToggleLayer::Project => 1,
            ToggleLayer::Profile => 2,
            ToggleLayer::Global | ToggleLayer::Default => 3,
        }]
    }

    pub fn tool_layers(&self) -> [&McpToolToggles; 4] {
        self.tools.each_ref()
    }

    pub fn tool_policy(&self, key: &str) -> ServerToolPolicy {
        super::tool_policy::resolve(key, self.tool_layers(), self.unreadable)
    }

    pub fn layers(&self) -> ToggleLayers<'_> {
        ToggleLayers {
            session: &self.session,
            project: &self.project,
            profile: &self.profile,
            global: &self.global,
        }
    }

    pub fn enabled(&self, key: &str) -> bool {
        self.fail_closed(decide(key, &self.layers())).enabled
    }

    pub fn fail_closed(&self, decision: ToggleDecision) -> ToggleDecision {
        if self.unreadable && decision.decided_by != ToggleLayer::Session {
            return ToggleDecision {
                enabled: false,
                decided_by: ToggleLayer::Default,
            };
        }
        decision
    }

    pub fn overridden_by_fail_closed(&self, raw: ToggleDecision) -> Option<ToggleDecision> {
        (self.unreadable && !matches!(raw.decided_by, ToggleLayer::Session | ToggleLayer::Default))
            .then_some(raw)
    }

    /// An `mcp.json` server named like a plugin key shares that toggle key, so it is never switched.
    pub fn server_enabled(&self, name: &str) -> bool {
        name.starts_with("plugin:") || self.enabled(name)
    }
}

pub fn global_toggle_layers() -> OwnedToggleLayers {
    let ((global, global_tools), _, readable) = resolved_global_and_profile_toggles(None);
    OwnedToggleLayers {
        global,
        tools: [
            Default::default(),
            Default::default(),
            Default::default(),
            global_tools,
        ],
        unreadable: !readable,
        ..Default::default()
    }
}

pub fn load_toggle_layers(
    session_toggles: &McpToggles,
    profile: Option<&str>,
    project_path: Option<&Path>,
) -> OwnedToggleLayers {
    let profile = crate::session::config::effective_profile(profile.unwrap_or_default());
    let ((global, global_tools), (profile_own, profile_tools), readable) =
        resolved_global_and_profile_toggles(Some(&profile));
    let ((project, project_tools), project_readable) = project_path
        .map(|path| project_toggles(&profile, path))
        .unwrap_or_else(|| (Default::default(), true));
    OwnedToggleLayers {
        session: session_toggles.clone(),
        project,
        profile: profile_own,
        global,
        tools: [
            Default::default(),
            project_tools,
            profile_tools,
            global_tools,
        ],
        unreadable: !(readable && project_readable),
    }
}

fn project_toggles(profile: &str, path: &Path) -> ((McpToggles, McpToolToggles), bool) {
    match crate::session::projects::find_by_canonical_path_strict(profile, path) {
        Ok(project) => (
            project
                .map(|project| {
                    (
                        project.overrides.mcp_toggles,
                        project.overrides.mcp_tool_toggles,
                    )
                })
                .unwrap_or_default(),
            true,
        ),
        Err(e) => {
            tracing::warn!(target: "acp.mcp", profile = %profile, error = %e, "failed to read the project registry for MCP toggles; undecided servers stay off");
            (Default::default(), false)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionToggleLayers {
    pub layers: OwnedToggleLayers,
    pub unreadable: Option<String>,
}

pub fn session_toggle_layers(
    profile: Option<&str>,
    session_id: &str,
    launch_path: &Path,
) -> SessionToggleLayers {
    let name = crate::session::config::effective_profile(profile.unwrap_or_default());
    let rows = crate::session::Storage::open_unwatched(&name).and_then(|storage| storage.load());
    // A session without a row has no switches; rows that cannot be read may hold some.
    let lost_switches = rows.is_err();
    let row = rows.map_err(|e| format!("{e:#}")).and_then(|rows| {
        rows.into_iter()
            .find(|row| row.id == session_id)
            .ok_or_else(|| format!("no session {session_id} in profile {name}"))
    });
    match row {
        Ok(row) => {
            let project = (!row.scratch).then(|| Path::new(row.project_registry_path()));
            let layers = load_toggle_layers(&row.mcp_toggles, Some(&name), project)
                .with_session_tools(&row.mcp_tool_toggles);
            SessionToggleLayers {
                unreadable: layers
                    .unreadable
                    .then(|| unreadable_layers_notice(&name, project)),
                layers,
            }
        }
        Err(reason) => {
            tracing::warn!(target: "acp.mcp", session = %session_id, error = %reason, "session MCP toggles unreadable; applying the project, profile and global layers only");
            let project = crate::git::GitWorktree::find_main_repo(launch_path)
                .unwrap_or_else(|_| launch_path.to_path_buf());
            let mut layers = load_toggle_layers(&McpToggles::new(), Some(&name), Some(&project));
            let mut outcome = "the project, profile and global toggles only";
            if lost_switches {
                // A tool the session switched off must not come back.
                layers.tools[0].all.read = Some(false);
                layers.tools[0].all.write = Some(false);
                outcome = "the project, profile and global server toggles and with every tool of configured servers switched off";
            }
            let mut reason = format!(
                "the session's own toggles are unreadable ({reason}), so the agent started with {outcome}"
            );
            if layers.unreadable {
                reason = format!(
                    "{reason}; also {}",
                    unreadable_layers_notice(&name, Some(&project))
                );
            }
            SessionToggleLayers {
                layers,
                unreadable: Some(reason),
            }
        }
    }
}

fn failure_note(layer: &str, error: &anyhow::Error) -> String {
    let cause: String = error
        .root_cause()
        .to_string()
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|character| !character.is_control())
        .take(120)
        .collect();
    match error.downcast_ref::<crate::session::LoadSource>() {
        Some(source) => format!(
            "{layer} {}: {cause}",
            crate::session::safe_load_label(&source.0.to_string_lossy())
        ),
        None => format!("{layer}: {cause}"),
    }
}

fn unreadable_layers_notice(profile: &str, project: Option<&Path>) -> String {
    let mut failures = Vec::new();
    if let Err(error) = crate::session::Config::load_mcp_layer() {
        failures.push(failure_note("global layer", &error));
    }
    if let Err(error) = crate::session::config::profile_config::load_profile_mcp_layer(profile) {
        failures.push(failure_note("profile layer", &error));
    }
    if let Some(path) = project {
        if let Err(error) = crate::session::projects::find_by_canonical_path_strict(profile, path) {
            failures.push(failure_note("project registry", &error));
        }
    }
    if failures.is_empty() {
        LAYERS_UNREADABLE.to_string()
    } else {
        format!("{LAYERS_UNREADABLE} ({})", failures.join("; "))
    }
}

const LAYERS_UNREADABLE: &str = "a global, profile or project toggle layer could not be read, so only the session's own choices apply and every other server stays off";

pub fn plugin_key(plugin_id: &str, server_name: &str) -> String {
    format!("plugin:{plugin_id}/{server_name}")
}

pub fn is_valid_key(key: &str) -> bool {
    match key.strip_prefix("plugin:") {
        Some(rest) => rest.split_once('/').is_some_and(|(plugin_id, name)| {
            aoe_plugin_api::PluginId::new(plugin_id).is_ok()
                && aoe_plugin_api::is_valid_mcp_server_name(name)
        }),
        None => !key.is_empty() && !key.chars().any(char::is_control),
    }
}

pub fn unknown_keys<'a>(
    layers: &ToggleLayers<'a>,
    known: &BTreeSet<String>,
) -> Vec<(ToggleLayer, &'a str)> {
    layers
        .in_order()
        .into_iter()
        .flat_map(|(layer, toggles)| {
            toggles
                .keys()
                .filter(|k| !known.contains(k.as_str()))
                .map(move |k| (layer, k.as_str()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(pairs: &[(&str, bool)]) -> McpToggles {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    #[test]
    fn session_beats_project_beats_profile_beats_global() {
        let mut global = t(&[("docs", false)]);
        let mut profile = t(&[("docs", true)]);
        let mut project = t(&[("docs", false)]);
        let mut session = t(&[("docs", true)]);
        let check = |s: &McpToggles, pr: &McpToggles, pf: &McpToggles, g: &McpToggles| {
            let d = decide(
                "docs",
                &ToggleLayers {
                    session: s,
                    project: pr,
                    profile: pf,
                    global: g,
                },
            );
            (d.enabled, d.decided_by)
        };
        assert_eq!(
            check(&session, &project, &profile, &global),
            (true, ToggleLayer::Session)
        );
        session.clear();
        assert_eq!(
            check(&session, &project, &profile, &global),
            (false, ToggleLayer::Project)
        );
        project.clear();
        assert_eq!(
            check(&session, &project, &profile, &global),
            (true, ToggleLayer::Profile)
        );
        profile.clear();
        assert_eq!(
            check(&session, &project, &profile, &global),
            (false, ToggleLayer::Global)
        );
        global.clear();
        assert_eq!(
            check(&session, &project, &profile, &global),
            (true, ToggleLayer::Default)
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_session_whose_row_cannot_be_read_gets_no_tool() {
        let guard = crate::session::test_support::isolate_app_dir();
        let profile = crate::session::get_profile_dir_path("default").unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("sessions.json"), "{ not json").unwrap();
        let layers = session_toggle_layers(Some("default"), "gone", guard.path()).layers;
        let policy = layers.tool_policy("docs");
        assert!(!policy.read && !policy.write);
    }

    #[test]
    #[serial_test::serial]
    fn an_unreadable_profile_layer_does_not_let_the_global_layer_override_it() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::create_profile("work").unwrap();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("docs", true)])).unwrap();
        let path = crate::session::config::profile_config::get_profile_config_path("work").unwrap();

        for broken in ["mcp = false\n", "[mcp\ndocs = false\n"] {
            std::fs::write(&path, broken).unwrap();
            let layers = load_toggle_layers(&t(&[("pinned", true)]), Some("work"), None);
            assert!(layers.unreadable, "{broken}");
            assert!(!layers.enabled("docs"), "{broken}");
            assert!(layers.enabled("pinned"), "{broken}");
            let decision = layers.fail_closed(decide("docs", &layers.layers()));
            assert_eq!(
                (decision.enabled, decision.decided_by),
                (false, ToggleLayer::Default)
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_unreadable_project_registry_does_not_let_lower_layers_override_it() {
        let guard = crate::session::test_support::isolate_app_dir();
        let repo = guard.path().join("demo");
        std::fs::create_dir_all(&repo).unwrap();
        crate::session::create_profile("work").unwrap();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("docs", true)])).unwrap();
        let path = crate::session::config::profile_config::get_profile_config_path("work").unwrap();
        std::fs::write(path, "[mcp.toggles]\ndocs = true\n").unwrap();
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("projects.json"),
            "{ not json",
        )
        .unwrap();

        let layers = load_toggle_layers(&t(&[("pinned", true)]), Some("work"), Some(&repo));

        assert!(layers.unreadable);
        assert!(!layers.enabled("docs"));
        assert!(layers.enabled("pinned"));
    }

    #[test]
    #[serial_test::serial]
    fn global_toggles_are_read_without_state_toml_and_fail_closed_on_their_own_table() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("pinned", false)])).unwrap();
        let state_path = crate::session::get_app_dir().unwrap().join("state.toml");
        std::fs::write(state_path, "not = [valid").unwrap();

        let ((global, _), _, readable) = resolved_global_and_profile_toggles(None);
        assert!(readable);
        assert_eq!(global, t(&[("pinned", false)]));

        let config_path = crate::session::get_app_dir().unwrap().join("config.toml");
        std::fs::write(config_path, "[mcp.toggles]\npinned = \"nope\"\n").unwrap();
        let ((global, _), _, readable) = resolved_global_and_profile_toggles(None);
        assert!(!readable);
        assert!(global.is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn session_layers_come_from_the_stored_row_and_its_project() {
        use crate::session::projects::{add, update_overrides, Project, ProjectScope};

        let guard = crate::session::test_support::isolate_app_dir();
        let repo = guard.path().join("demo");
        std::fs::create_dir_all(&repo).unwrap();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("g", false)])).unwrap();
        add(
            "default",
            ProjectScope::Global,
            Project::new("demo", repo.to_string_lossy(), ProjectScope::Global),
            false,
        )
        .unwrap();
        update_overrides("default", ProjectScope::Global, "demo", |ov| {
            ov.mcp_toggles = t(&[("docs", false)]);
        })
        .unwrap();
        let mut project_row = crate::session::Instance::new("in project", &repo.to_string_lossy());
        project_row.mcp_toggles = t(&[("s", true)]);
        let mut scratch_row = crate::session::Instance::new("scratch", &repo.to_string_lossy());
        scratch_row.scratch = true;
        let (project_id, scratch_id) = (project_row.id.clone(), scratch_row.id.clone());
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows.extend([project_row, scratch_row]);
                Ok(())
            })
            .unwrap();

        let elsewhere = guard.path().join("elsewhere");
        assert_eq!(
            session_toggle_layers(Some("default"), &project_id, &elsewhere),
            SessionToggleLayers {
                layers: OwnedToggleLayers {
                    session: t(&[("s", true)]),
                    project: t(&[("docs", false)]),
                    profile: McpToggles::new(),
                    global: t(&[("g", false)]),
                    tools: Default::default(),
                    unreadable: false,
                },
                unreadable: None,
            }
        );
        assert_eq!(
            session_toggle_layers(Some("default"), &scratch_id, &repo).layers,
            OwnedToggleLayers {
                global: t(&[("g", false)]),
                ..Default::default()
            },
            "a scratch session resolves without its path's project"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_workspace_session_takes_the_project_layer_from_its_launch_repo() {
        use crate::session::projects::{add, update_overrides, Project, ProjectScope};

        let guard = crate::session::test_support::isolate_app_dir();
        let main = guard.path().join("main");
        let workspace = guard.path().join("ws");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(workspace.join("main")).unwrap();
        add(
            "default",
            ProjectScope::Global,
            Project::new("main", main.to_string_lossy(), ProjectScope::Global),
            false,
        )
        .unwrap();
        update_overrides("default", ProjectScope::Global, "main", |ov| {
            ov.mcp_toggles = t(&[("docs", false)]);
        })
        .unwrap();
        let mut row = crate::session::Instance::new("ws", &workspace.to_string_lossy());
        row.workspace_info = Some(crate::session::WorkspaceInfo {
            branch: "b".into(),
            workspace_dir: workspace.to_string_lossy().into_owned(),
            repos: vec![crate::session::WorkspaceRepo {
                name: "main".into(),
                source_path: main.to_string_lossy().into_owned(),
                branch: "b".into(),
                worktree_path: workspace.join("main").to_string_lossy().into_owned(),
                main_repo_path: main.to_string_lossy().into_owned(),
                managed_by_aoe: true,
                branch_preexisting: false,
                base_branch: None,
                base_branch_override: None,
                diff_base_generation: 0,
            }],
            created_at: crate::time::Timestamp::now(),
            cleanup_on_delete: true,
        });
        let id = row.id.clone();
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows.push(row);
                Ok(())
            })
            .unwrap();

        let layers = session_toggle_layers(Some("default"), &id, &workspace).layers;

        assert_eq!(layers.project, t(&[("docs", false)]));
    }
}
