use std::collections::BTreeSet;
use std::path::Path;

pub use aoe_daemon_client::McpToggles;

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

pub fn resolved_global_and_profile_toggles(
    profile: Option<&str>,
) -> (McpToggles, McpToggles, bool) {
    let mut readable = true;
    let global = crate::session::Config::load_mcp_toggles().unwrap_or_else(|e| {
            readable = false;
            tracing::warn!(target: "acp.mcp", error = %e, "failed to load global MCP toggles; undecided servers stay off");
            McpToggles::new()
        });
    let profile = profile
        .map(|name| {
            crate::session::config::profile_config::load_profile_mcp_toggles(name).unwrap_or_else(|e| {
                readable = false;
                tracing::warn!(target: "acp.mcp", profile = %name, error = %e, "failed to load profile MCP toggles; undecided servers stay off");
                McpToggles::new()
            })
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
    pub unreadable: bool,
}

impl OwnedToggleLayers {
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
    let (global, _, readable) = resolved_global_and_profile_toggles(None);
    OwnedToggleLayers {
        global,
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
    let (global, profile_own, readable) = resolved_global_and_profile_toggles(Some(&profile));
    let (project, project_readable) = project_path
        .map(|path| project_toggles(&profile, path))
        .unwrap_or_else(|| (McpToggles::new(), true));
    OwnedToggleLayers {
        session: session_toggles.clone(),
        project,
        profile: profile_own,
        global,
        unreadable: !(readable && project_readable),
    }
}

fn project_toggles(profile: &str, path: &Path) -> (McpToggles, bool) {
    match crate::session::projects::find_by_canonical_path_strict(profile, path) {
        Ok(project) => (
            project
                .map(|project| project.overrides.mcp_toggles)
                .unwrap_or_default(),
            true,
        ),
        Err(e) => {
            tracing::warn!(target: "acp.mcp", profile = %profile, error = %e, "failed to read the project registry for MCP toggles; undecided servers stay off");
            (McpToggles::new(), false)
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
    let row = crate::session::Storage::open_unwatched(&name)
        .and_then(|storage| storage.load())
        .map_err(|e| format!("{e:#}"))
        .and_then(|rows| {
            rows.into_iter()
                .find(|row| row.id == session_id)
                .ok_or_else(|| format!("no session {session_id} in profile {name}"))
        });
    match row {
        Ok(row) => {
            let project = (!row.scratch).then(|| Path::new(row.project_registry_path()));
            let layers = load_toggle_layers(&row.mcp_toggles, Some(&name), project);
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
            let layers = load_toggle_layers(&McpToggles::new(), Some(&name), Some(&project));
            let mut reason = format!(
                "the session's own toggles are unreadable ({reason}), so the agent started with the project, profile and global toggles only"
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
    if let Err(error) = crate::session::Config::load_mcp_toggles() {
        failures.push(failure_note("global layer", &error));
    }
    if let Err(error) = crate::session::config::profile_config::load_profile_mcp_toggles(profile) {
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
    fn absent_key_inherits_from_upper_layer() {
        let empty = McpToggles::new();
        let global = t(&[("a", false)]);
        let layers = ToggleLayers {
            session: &empty,
            project: &empty,
            profile: &empty,
            global: &global,
        };
        let b = decide("b", &layers);
        assert_eq!((b.enabled, b.decided_by), (true, ToggleLayer::Default));
        let a = decide("a", &layers);
        assert_eq!((a.enabled, a.decided_by), (false, ToggleLayer::Global));
    }

    #[test]
    fn explicit_value_equal_to_inherited_is_kept() {
        let empty = McpToggles::new();
        let session = t(&[("a", false)]);
        let mut global = t(&[("a", false)]);
        let d = decide(
            "a",
            &ToggleLayers {
                session: &session,
                project: &empty,
                profile: &empty,
                global: &global,
            },
        );
        assert_eq!((d.enabled, d.decided_by), (false, ToggleLayer::Session));
        global.insert("a".into(), true);
        let d = decide(
            "a",
            &ToggleLayers {
                session: &session,
                project: &empty,
                profile: &empty,
                global: &global,
            },
        );
        assert_eq!((d.enabled, d.decided_by), (false, ToggleLayer::Session));
    }

    #[test]
    #[serial_test::serial]
    fn profile_entry_keeps_global_entries_for_other_keys() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("a", false)])).unwrap();
        crate::session::update_profile_config("work", |p| {
            p.overrides
                .insert("mcp".into(), serde_json::json!({"toggles": {"b": false}}));
            Ok(())
        })
        .unwrap();

        let (global, profile, readable) = resolved_global_and_profile_toggles(Some("work"));
        assert!(readable);
        assert_eq!(global, t(&[("a", false)]));
        assert_eq!(profile, t(&[("b", false)]));
        assert_eq!(
            crate::session::resolve_config("work").unwrap().mcp.toggles,
            t(&[("a", false), ("b", false)])
        );

        let (global, profile, _) = resolved_global_and_profile_toggles(None);
        assert_eq!((global, profile), (t(&[("a", false)]), McpToggles::new()));
    }

    #[test]
    #[serial_test::serial]
    fn an_unreadable_profile_layer_keeps_undecided_servers_off() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("pinned", false)])).unwrap();
        crate::session::update_profile_config("work", |p| {
            p.overrides
                .insert("mcp".into(), serde_json::json!({"toggles": {"x": true}}));
            Ok(())
        })
        .unwrap();
        let path = crate::session::config::profile_config::get_profile_config_path("work").unwrap();
        std::fs::write(path, "{ not a profile config").unwrap();

        let layers = load_toggle_layers(&t(&[("forced", true)]), Some("work"), None);
        assert!(layers.unreadable);
        assert!(!layers.enabled("undecided"));
        assert!(!layers.enabled("pinned"));
        assert!(layers.enabled("forced"));

        let readable = load_toggle_layers(&McpToggles::new(), Some("default"), None);
        assert!(!readable.unreadable);
        assert!(readable.enabled("undecided"));
    }

    #[test]
    #[serial_test::serial]
    fn an_unrelated_bad_profile_override_does_not_hide_the_profile_toggles() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::create_profile("work").unwrap();
        let path = crate::session::config::profile_config::get_profile_config_path("work").unwrap();
        std::fs::write(
            path,
            "[worktree]\nenabled = \"yes\"\n[mcp.toggles]\npinned = false\n",
        )
        .unwrap();

        let layers = load_toggle_layers(&McpToggles::new(), Some("work"), None);

        assert!(!layers.unreadable);
        assert_eq!(layers.profile, t(&[("pinned", false)]));
        assert!(layers.enabled("undecided"));
    }

    #[test]
    #[serial_test::serial]
    fn a_malformed_description_does_not_hide_the_profile_toggles() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::create_profile("work").unwrap();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("docs", true)])).unwrap();
        let path = crate::session::config::profile_config::get_profile_config_path("work").unwrap();
        std::fs::write(path, "description = 42\n[mcp.toggles]\ndocs = false\n").unwrap();

        let layers = load_toggle_layers(&McpToggles::new(), Some("work"), None);

        assert!(!layers.unreadable);
        assert!(!layers.enabled("docs"));
    }

    #[test]
    #[serial_test::serial]
    fn a_non_table_profile_mcp_value_is_unreadable_and_an_absent_one_inherits() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::create_profile("work").unwrap();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("docs", false)])).unwrap();
        let path = crate::session::config::profile_config::get_profile_config_path("work").unwrap();

        std::fs::write(&path, "mcp = false\n").unwrap();
        let layers = load_toggle_layers(&McpToggles::new(), Some("work"), None);
        assert!(layers.unreadable);
        assert!(!layers.enabled("undecided"));

        std::fs::write(&path, "[mcp]\n").unwrap();
        let layers = load_toggle_layers(&McpToggles::new(), Some("work"), None);
        assert!(!layers.unreadable);
        assert!(!layers.enabled("docs"));
        assert!(layers.enabled("undecided"));

        std::fs::write(&path, "description = \"x\"\n").unwrap();
        let layers = load_toggle_layers(&McpToggles::new(), Some("work"), None);
        assert!(!layers.unreadable);
        assert!(!layers.enabled("docs"));

        std::fs::write(&path, "[mcp.toggles]\ndocs = \"no\"\n").unwrap();
        let layers = load_toggle_layers(&McpToggles::new(), Some("work"), None);
        assert!(layers.unreadable);

        std::fs::write(&path, "mcp = 5\n").unwrap();
        let error =
            crate::session::config::profile_config::load_profile_mcp_toggles("work").unwrap_err();
        assert!(format!("{error:#}").contains("is not a table"), "{error:#}");
        let layers = load_toggle_layers(&McpToggles::new(), Some("work"), None);
        assert!(layers.unreadable);

        std::fs::write(&path, "description = 5\n[mcp.toggles]\ndocs = false\n").unwrap();
        let layers = load_toggle_layers(&McpToggles::new(), Some("work"), None);
        assert!(!layers.unreadable);
        assert_eq!(layers.profile, t(&[("docs", false)]));
        assert!(!layers.enabled("docs"));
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
    fn an_unreadable_layer_posts_a_notice_even_when_the_session_row_is_found() {
        let guard = crate::session::test_support::isolate_app_dir();
        crate::session::create_profile("work").unwrap();
        let repo = guard.path().join("demo");
        std::fs::create_dir_all(&repo).unwrap();
        let row = crate::session::Instance::new("in project", &repo.to_string_lossy());
        let id = row.id.clone();
        crate::session::Storage::new_unwatched("work")
            .unwrap()
            .update(|rows, _| {
                rows.push(row);
                Ok(())
            })
            .unwrap();
        let path = crate::session::config::profile_config::get_profile_config_path("work").unwrap();
        std::fs::write(&path, "{ not a profile config").unwrap();

        let got = session_toggle_layers(Some("work"), &id, &repo);

        assert!(got.layers.unreadable);
        let notice = got.unreadable.as_deref().unwrap();
        assert!(notice.contains("toggle layer"), "{notice}");
        assert!(
            notice.contains(&format!("profile layer {}:", path.display())),
            "{notice}"
        );
        assert!(notice.contains("TOML parse error"), "{notice}");
        assert!(!notice.contains("not a profile config"), "{notice}");
        assert!(session_toggle_layers(Some("work"), "no-such-row", &repo)
            .unreadable
            .is_some_and(|reason| reason.contains("no-such-row")));
    }

    #[test]
    #[serial_test::serial]
    fn global_toggles_are_read_without_state_toml_and_fail_closed_on_their_own_table() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("pinned", false)])).unwrap();
        let state_path = crate::session::get_app_dir().unwrap().join("state.toml");
        std::fs::write(state_path, "not = [valid").unwrap();

        let (global, _, readable) = resolved_global_and_profile_toggles(None);
        assert!(readable);
        assert_eq!(global, t(&[("pinned", false)]));

        let config_path = crate::session::get_app_dir().unwrap().join("config.toml");
        std::fs::write(config_path, "[mcp.toggles]\npinned = \"nope\"\n").unwrap();
        let (global, _, readable) = resolved_global_and_profile_toggles(None);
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

    #[test]
    #[serial_test::serial]
    fn an_unreadable_session_keeps_every_layer_it_can_still_resolve() {
        use crate::session::projects::{add, update_overrides, Project, ProjectScope};

        let guard = crate::session::test_support::isolate_app_dir();
        let repo = guard.path().join("demo");
        std::fs::create_dir_all(&repo).unwrap();
        crate::session::create_profile("work").unwrap();
        crate::session::update_config(|c| c.mcp.toggles = t(&[("g", false)])).unwrap();
        crate::session::update_profile_config("work", |p| {
            p.overrides
                .insert("mcp".into(), serde_json::json!({"toggles": {"p": false}}));
            Ok(())
        })
        .unwrap();
        add(
            "work",
            ProjectScope::Global,
            Project::new("demo", repo.to_string_lossy(), ProjectScope::Global),
            false,
        )
        .unwrap();
        update_overrides("work", ProjectScope::Global, "demo", |ov| {
            ov.mcp_toggles = t(&[("docs", false)]);
        })
        .unwrap();

        let got = session_toggle_layers(Some("work"), "no-such-row", &repo);

        assert_eq!(
            got.layers,
            OwnedToggleLayers {
                session: McpToggles::new(),
                project: t(&[("docs", false)]),
                profile: t(&[("p", false)]),
                global: t(&[("g", false)]),
                unreadable: false,
            }
        );
        assert!(
            got.unreadable
                .as_deref()
                .is_some_and(|reason| reason.contains("no-such-row")),
            "{got:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn no_profile_reads_the_default_profiles_layer() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::create_profile("work").unwrap();
        crate::session::update_config(|c| c.default_profile = "work".into()).unwrap();
        crate::session::update_profile_config("work", |p| {
            p.overrides.insert(
                "mcp".into(),
                serde_json::json!({"toggles": {"docs": false}}),
            );
            Ok(())
        })
        .unwrap();

        for profile in [None, Some(""), Some("work")] {
            assert_eq!(
                load_toggle_layers(&McpToggles::new(), profile, None).profile,
                t(&[("docs", false)]),
                "{profile:?}"
            );
        }
        assert!(global_toggle_layers().profile.is_empty());
    }

    #[test]
    fn plugin_key_format() {
        assert_eq!(plugin_key("acme.tools", "docs"), "plugin:acme.tools/docs");
    }

    #[test]
    fn keys_are_server_names_or_plugin_keys() {
        let long = "d".repeat(129);
        for (key, valid) in [
            ("docs", true),
            ("my.server_2-x", true),
            ("plugin:acme.tools/docs", true),
            ("Team Docs", true),
            ("dokumentation-ä", true),
            (long.as_str(), true),
            ("-docs", true),
            ("a/b", true),
            ("", false),
            ("do\ncs", false),
            ("tab\tname", false),
            ("plugin:", false),
            ("plugin:x", false),
            ("plugin:acme.tools", false),
            ("plugin:Acme/docs", false),
            ("plugin:acme/", false),
            ("plugin:/docs", false),
            ("plugin:acme/do/cs", false),
            ("plugin:acme/../x", false),
        ] {
            assert_eq!(is_valid_key(key), valid, "{key}");
        }
    }

    #[test]
    fn unknown_keys_lists_unmatched_with_layer() {
        let empty = McpToggles::new();
        let session = t(&[("known", true), ("gone", false)]);
        let global = t(&[("stale", true)]);
        let layers = ToggleLayers {
            session: &session,
            project: &empty,
            profile: &empty,
            global: &global,
        };
        let known: BTreeSet<String> = ["known".to_string()].into();
        let mut got = unknown_keys(&layers, &known);
        got.sort_by_key(|(_, k)| *k);
        assert_eq!(
            got,
            vec![
                (ToggleLayer::Session, "gone"),
                (ToggleLayer::Global, "stale")
            ]
        );
    }
}
