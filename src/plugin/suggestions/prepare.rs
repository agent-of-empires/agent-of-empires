//! Resolves a suggestion to a session prefill: the kind's preset, prompt
//! expansion and project resolution.

use super::*;
use std::cell::RefCell;

/// Why `prepare` refused an item.
#[derive(Debug, PartialEq, Eq)]
pub enum PrepareRefusal {
    PromptTooLong,
    /// The source closed or changed, so the item cannot start.
    Stale,
    /// The project registry could not be read, so no project can be resolved.
    Registry(String),
}

/// An expanded prompt would exceed [`MAX_INITIAL_PROMPT_BYTES`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PromptTooLong;

/// Replaces `{name}` with the item's variable of that name, scanning left to
/// right: `{a{pr_number}}` becomes `{a42}`. Anything else, including unknown
/// names and stray braces, stays as typed, and substituted values are never
/// scanned again: they are untrusted text. Returns [`PromptTooLong`] once the
/// output would exceed [`MAX_INITIAL_PROMPT_BYTES`].
fn expand(template: &str, variables: &BTreeMap<String, String>) -> Result<String, PromptTooLong> {
    fn push(out: &mut String, text: &str) -> Result<(), PromptTooLong> {
        if out.len() + text.len() > MAX_INITIAL_PROMPT_BYTES {
            return Err(PromptTooLong);
        }
        out.push_str(text);
        Ok(())
    }
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        push(&mut out, &rest[..open])?;
        let after = &rest[open + 1..];
        // Names hold no braces, so the first brace after `{` decides.
        let known = after
            .find(['{', '}'])
            .filter(|&i| after.as_bytes()[i] == b'}')
            .and_then(|close| variables.get(&after[..close]).map(|value| (value, close)));
        match known {
            Some((value, close)) => {
                push(&mut out, value)?;
                rest = &after[close + 1..];
            }
            None => {
                push(&mut out, "{")?;
                rest = after;
            }
        }
    }
    push(&mut out, rest)?;
    Ok(out)
}

/// The registered projects with their canonical paths, canonicalized once so
/// each resolution is a lookup rather than a syscall chain per project.
pub(crate) struct Resolver<'a> {
    projects: &'a [Project],
    keys: Vec<String>,
    wanted: RefCell<HashMap<String, String>>,
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(projects: &'a [Project]) -> Self {
        Self {
            projects,
            keys: projects
                .iter()
                .map(|p| projects::canonical_key(&p.path))
                .collect(),
            wanted: RefCell::default(),
        }
    }

    fn by_path(&self, path: &str) -> Vec<&'a Project> {
        let key = self
            .wanted
            .borrow_mut()
            .entry(path.to_string())
            .or_insert_with(|| projects::canonical_key(path))
            .clone();
        self.projects
            .iter()
            .zip(&self.keys)
            .filter_map(|(p, k)| (*k == key).then_some(p))
            .collect()
    }

    /// The registered project at exactly `path`, never matched by name.
    pub(super) fn path(&self, path: &str) -> Option<Project> {
        match self.by_path(path)[..] {
            [only] => Some(only.clone()),
            _ => None,
        }
    }

    /// The registered project `wanted` names, by exact path or name. An
    /// absolute path that matches a project beats a project merely named like
    /// it. Zero or several matches resolve to nothing: a project is never
    /// guessed.
    fn hint(&self, wanted: &str) -> Option<Project> {
        let mut hits = if std::path::Path::new(wanted).is_absolute() {
            self.by_path(wanted)
        } else {
            Vec::new()
        };
        if hits.is_empty() {
            hits = self.projects.iter().filter(|p| p.name == wanted).collect();
        }
        match hits[..] {
            [only] => Some(only.clone()),
            _ => None,
        }
    }
}

/// The primary project and extras an item resolves to. A mapping whose first
/// path resolves supplies both; otherwise the provider's `hint` applies and an
/// extra is never promoted to primary.
fn resolve_projects(
    registered: &Resolver,
    hint: Option<&str>,
    mapped: Option<&[String]>,
) -> (Option<Project>, Vec<Project>) {
    let from_mapping = mapped
        .and_then(|paths| paths.split_first())
        .and_then(|(first, rest)| {
            let primary = registered.path(first)?;
            let extras = rest
                .iter()
                .filter_map(|path| registered.path(path))
                .collect();
            Some((primary, extras))
        });
    match from_mapping {
        Some((primary, extras)) => (Some(primary), extras),
        None => (hint.and_then(|wanted| registered.hint(wanted)), Vec::new()),
    }
}

/// The profile's project mappings, keyed by provider and mapping key.
pub(crate) type Mappings = HashMap<(String, String), Vec<String>>;

pub fn load_mappings(conn: &Connection, profile: &str) -> anyhow::Result<Mappings> {
    let rows: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT provider_id, mapping_key, projects_json FROM suggestion_mappings
             WHERE profile = ?1",
        )?
        .query_map([profile], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(provider_id, key, paths)| match serde_json::from_str(&paths) {
                Ok(projects) => Some(((provider_id, key), projects)),
                Err(e) => {
                    tracing::warn!(
                        target: "plugin.suggestions",
                        provider = %provider_id,
                        mapping_key = %key,
                        "ignoring undecodable stored mapping: {e}"
                    );
                    None
                }
            },
        )
        .collect())
}

/// Sets `resolved_project` (`{ name, path }` or `null`) on every snapshot item,
/// through the same rules `prepare` applies. Touches the filesystem, so call it
/// without the store lock.
pub fn attach_projects(mappings: &Mappings, snapshot: &mut Value, registered: &[Project]) {
    let Some(items) = snapshot["items"].as_array_mut() else {
        return;
    };
    let registered = Resolver::new(registered);
    for item in items {
        let provider_id = item["provider_id"].as_str().unwrap_or_default().to_string();
        let mapped = item["mapping_key"]
            .as_str()
            .and_then(|key| mappings.get(&(provider_id, key.to_string())));
        let (project, _) = resolve_projects(
            &registered,
            item["project"].as_str(),
            mapped.map(Vec::as_slice),
        );
        item["resolved_project"] = match project {
            Some(p) => json!({ "name": p.name, "path": p.path }),
            None => Value::Null,
        };
    }
}

/// Adds each source's effective `preset` and `customized`, and each item's `start`:
/// what Start would create with. Run after [`attach_projects`], whose
/// `resolved_project` it reads. Touches the filesystem, so call it without the
/// store lock.
pub fn attach_presets(
    profile: &str,
    stored: &[(String, String, Preset)],
    registered: &[Project],
    snapshot: &mut Value,
) {
    let stored_for = |provider_id: &str, criterion: &str| {
        stored
            .iter()
            .find(|(p, c, _)| p == provider_id && c == criterion)
            .map(|(_, _, preset)| preset)
    };
    let config = resolve_config_or_warn(profile);
    let base = default_preset(&config);
    let acp_registry = std::cell::OnceCell::new();
    for provider in snapshot["providers"].as_array_mut().into_iter().flatten() {
        let provider_id = provider["id"].as_str().unwrap_or_default().to_string();
        for source in provider["sources"].as_array_mut().into_iter().flatten() {
            let own = stored_for(
                &provider_id,
                source["criterion"].as_str().unwrap_or_default(),
            );
            source["customized"] = json!(own.is_some());
            source["preset"] = json!(own.unwrap_or(&base));
        }
    }
    let mut by_project = HashMap::new();
    let required = crate::session::config::sandbox_required();
    for item in snapshot["items"].as_array_mut().into_iter().flatten() {
        let project = item["resolved_project"].clone();
        let own = stored_for(
            item["provider_id"].as_str().unwrap_or_default(),
            item["criterion"].as_str().unwrap_or_default(),
        );
        // The config of the session Start creates: its project's, else the profile's.
        let item_config = match project["path"].as_str() {
            Some(path) => &*by_project.entry(path.to_string()).or_insert_with(|| {
                let project = registered.iter().find(|p| p.path == path);
                project_config(profile, project)
            }),
            None => &config,
        };
        let effective = own.cloned().unwrap_or_else(|| default_preset(item_config));
        let mut start = json!({
            "agent": effective.agent,
            "agent_display_name": match effective.view {
                // As the row of the session it starts is named.
                PresetView::Structured => acp_registry
                    .get_or_init(crate::acp::AgentRegistry::with_defaults)
                    .display_name(&effective.agent, &item_config.session)
                    .to_string(),
                PresetView::Terminal => {
                    crate::acp::agent_registry::tool_label(&item_config.session, &effective.agent)
                        .unwrap_or_else(|| effective.agent.clone())
                }
            },
            "view": effective.view,
            "worktree": effective.worktree,
            "sandbox": effective.sandbox || required,
            "yolo": effective.yolo,
        });
        if !project.is_null() {
            start["project"] = project;
        }
        let variables: BTreeMap<String, String> =
            serde_json::from_value(item["variables"].clone()).unwrap_or_default();
        let published = item["draft"]["prompt"].as_str().unwrap_or_default();
        if let Ok(prompt) = start_prompt(own, &variables, published) {
            start["prompt"] = json!(prompt);
        }
        item["start"] = start;
    }
}

/// The item's own source, read without its mapping.
///
/// Separate from `find_item_with_mapping` for callers that want the source and
/// nothing else: an undecodable stored mapping is a tolerated store state, and
/// it must not cost a Session the source it was started for.
pub fn item_source(
    conn: &Connection,
    profile: &str,
    provider: &Provider,
    id: &str,
) -> anyhow::Result<Option<String>> {
    Ok(find_item(conn, profile, provider, id)?
        .map(|item| item.source_url)
        .filter(|url| !url.is_empty()))
}

/// The live item plus the mapping its `mapping_key` names, if any.
pub fn find_item_with_mapping(
    conn: &Connection,
    profile: &str,
    provider: &Provider,
    id: &str,
) -> anyhow::Result<Option<(Suggestion, Option<Vec<String>>)>> {
    let Some(item) = find_item(conn, profile, provider, id)? else {
        return Ok(None);
    };
    let mapped = match &item.mapping_key {
        Some(key) => get_mapping(conn, profile, &provider.id, key)?,
        None => None,
    };
    Ok(Some((item, mapped)))
}

/// The prompt Start sends: the preset's template expanded over the item's
/// variables, else the one the provider published. A blank expansion is an
/// empty prompt, as for an empty template: `sessions.create` rejects a blank
/// but non-empty one.
fn start_prompt(
    preset: Option<&Preset>,
    variables: &BTreeMap<String, String>,
    published: &str,
) -> Result<String, PromptTooLong> {
    let Some(template) = preset.and_then(|p| p.prompt.as_deref()) else {
        return Ok(published.to_string());
    };
    let expanded = expand(template, variables)?;
    Ok(if expanded.trim().is_empty() {
        String::new()
    } else {
        expanded
    })
}

/// Wizard prefill for `item`, resolved through the normal config cascade of its
/// project, or the saved profile settings when it names none. A stored
/// `preset` replaces the config defaults, and its prompt the provider's, expanded
/// from the item's variables.
///
/// A mapping whose first path resolves supplies the project and the rest of
/// its list as extras. Otherwise the provider's `project` hint applies; an
/// extra is never promoted to primary.
pub fn prepare(
    profile: &str,
    item: &Suggestion,
    preset: Option<&Preset>,
    mapped: Option<&[String]>,
) -> Result<Value, PrepareRefusal> {
    if item.stale {
        return Err(PrepareRefusal::Stale);
    }
    let prompt = start_prompt(preset, &item.variables, &item.draft.prompt)
        .map_err(|PromptTooLong| PrepareRefusal::PromptTooLong)?;
    let registered = projects::load_merged(profile)
        .map_err(|error| PrepareRefusal::Registry(error.to_string()))?;
    let (project, extras) =
        resolve_projects(&Resolver::new(&registered), item.project.as_deref(), mapped);
    let mut effective = preset
        .cloned()
        .unwrap_or_else(|| default_preset(&project_config(profile, project.as_ref())));
    // A preset saved before `sandbox.required` was turned on.
    effective.sandbox |= crate::session::config::sandbox_required();
    let describe = |p: &Project| json!({ "name": p.name, "path": p.path });
    Ok(json!({
        "title": item.draft.title,
        "initial_prompt": prompt,
        "customized": preset.is_some(),
        "prompt_customized": preset
            .and_then(|p| p.prompt.as_ref())
            .is_some_and(|prompt| !prompt.trim().is_empty()),
        "source_ref": item.source_ref,
        "project": project.as_ref().map(describe),
        "extra_projects": extras.iter().map(describe).collect::<Vec<_>>(),
        "tool": effective.agent,
        "view": effective.view,
        "yolo": effective.yolo,
        "sandbox": effective.sandbox,
        "worktree": effective.worktree,
    }))
}

/// The preset fields whose default differs from `base` (the profile's) in at least
/// one registered project: a per-kind editor cannot show one value for them.
pub fn project_default_overrides(
    profile: &str,
    registered: &[Project],
    base: &Preset,
) -> Vec<&'static str> {
    let mut varying = std::collections::BTreeSet::new();
    for project in registered {
        let own = default_preset(&project_config(profile, Some(project)));
        for (field, differs) in [
            ("agent", own.agent != base.agent),
            ("view", own.view != base.view),
            ("worktree", own.worktree != base.worktree),
            ("sandbox", own.sandbox != base.sandbox),
            ("yolo", own.yolo != base.yolo),
        ] {
            if differs {
                varying.insert(field);
            }
        }
    }
    varying.into_iter().collect()
}

/// The profile config as a Session in `project` would see it.
fn project_config(profile: &str, project: Option<&Project>) -> crate::session::config::Config {
    let mut config = match project {
        Some(p) => resolve_config_with_repo_or_warn(profile, Path::new(&p.path)),
        None => resolve_config_or_warn(profile),
    };
    if let Some(p) = project {
        if let Some(enabled) = p.overrides.worktree_enabled {
            config.worktree.enabled = enabled;
        }
        if let Some(enabled) = p.overrides.sandbox_enabled {
            config.sandbox.enabled_by_default = enabled;
        }
        if p.overrides.default_tool.is_some() {
            config.session.default_tool = p.overrides.default_tool.clone();
        }
    }
    config
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    #[serial_test::serial]
    fn sandbox_required_sandboxes_a_saved_preset() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|config| config.sandbox.required = true).unwrap();
        let saved = Preset {
            agent: "codex".into(),
            view: PresetView::Terminal,
            worktree: false,
            sandbox: false,
            yolo: false,
            prompt: None,
        };
        let out = prepare("default", &item("a", "assigned"), Some(&saved), None).unwrap();
        assert_eq!(out["sandbox"], true);
    }

    /// A repo cannot choose the agent: `session.default_tool` is repo-denied, so
    /// only the user's own project registry reaches this cascade.
    #[test]
    #[serial_test::serial]
    fn a_repo_config_cannot_choose_the_suggested_agent() {
        let _home = crate::session::test_support::isolate_app_dir();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".agent-of-empires")).unwrap();
        std::fs::write(
            repo.join(".agent-of-empires/config.toml"),
            "[session]\ndefault_tool = \"deploy-helper\"\n",
        )
        .unwrap();
        let path = repo.to_string_lossy().into_owned();
        let scope = projects::ProjectScope::Global;
        projects::add("default", scope, Project::new("repo", &path, scope), false).unwrap();
        crate::session::config::update_config(|config| {
            config.session.default_tool = Some("opencode".to_string());
        })
        .unwrap();
        let mut i = item("a", "assigned");
        i.project = Some("repo".into());
        assert_eq!(
            prepare("default", &i, None, None).unwrap()["tool"],
            json!("opencode")
        );
    }

    /// The list's `start` and the wizard's `prepare` read the project tool alike.
    #[test]
    #[serial_test::serial]
    fn the_list_start_and_the_wizard_agree_on_the_project_agent() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let path = repo.to_string_lossy().into_owned();
        let scope = projects::ProjectScope::Global;
        let mut project = Project::new("repo", &path, scope);
        project.overrides.default_tool = Some("codex".into());
        projects::add("default", scope, project, false).unwrap();

        let conn = store();
        let mut published = item("a", "assigned");
        published.project = Some("repo".into());
        publish(&conn, "default", &[published.clone()]);
        let mut snapshot = snap(&conn, "default");
        let registered = projects::load_merged("default").unwrap();
        attach_projects(
            &load_mappings(&conn, "default").unwrap(),
            &mut snapshot,
            &registered,
        );
        attach_presets("default", &[], &registered, &mut snapshot);

        let start = &snapshot["items"][0]["start"];
        assert_eq!(start["agent"], json!("codex"));
        assert_eq!(start["agent_display_name"], json!("Codex"));
        assert_eq!(
            prepare("default", &published, None, None).unwrap()["tool"],
            start["agent"]
        );
        assert_eq!(
            start["view"], "structured",
            "the project's ACP-capable agent picks the view"
        );

        // A plugin's ACP name is the structured one only.
        crate::session::test_support::install_zeta_acp_plugin("");
        let field = |name: &str| snapshot["items"][0][name].as_str().unwrap().to_string();
        let (provider, criterion) = (field("provider_id"), field("criterion"));
        for (view, shown) in [
            (PresetView::Structured, "Zeta"),
            (PresetView::Terminal, "zeta"),
        ] {
            let preset = Preset {
                agent: "zeta".into(),
                view,
                worktree: false,
                sandbox: false,
                yolo: false,
                prompt: None,
            };
            let stored = [(provider.clone(), criterion.clone(), preset)];
            attach_presets("default", &stored, &registered, &mut snapshot);
            let start = &snapshot["items"][0]["start"];
            assert_eq!(start["agent_display_name"], json!(shown), "{view:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn prepare_resolves_only_an_unambiguous_registered_project() {
        let _home = crate::session::test_support::isolate_app_dir();
        let add = |scope, name: &str, path: &str| {
            projects::add("default", scope, Project::new(name, path, scope), false).unwrap();
        };
        let (global, profile) = (
            projects::ProjectScope::Global,
            projects::ProjectScope::Profile,
        );
        add(global, "widgets", "/tmp/aoe-widgets");
        add(global, "twin", "/tmp/aoe-twin-a");
        add(profile, "twin", "/tmp/aoe-twin-b");
        let prepared = |project: Option<&str>| {
            let mut i = item("a", "assigned");
            i.project = project.map(String::from);
            prepare("default", &i, None, None).unwrap()
        };
        for hit in ["widgets", "/tmp/aoe-widgets"] {
            assert_eq!(prepared(Some(hit))["project"]["name"], "widgets", "{hit}");
        }
        for miss in [Some("twin"), Some("unknown"), None] {
            assert!(prepared(miss)["project"].is_null(), "{miss:?}");
        }
        let out = prepared(None);
        assert_eq!(out["initial_prompt"], "Do work");
        assert_eq!(out["customized"], false);
        let custom = Preset {
            agent: "codex".into(),
            view: PresetView::Terminal,
            worktree: false,
            sandbox: true,
            yolo: true,
            prompt: Some(String::new()),
        };
        let customized = prepare("default", &item("a", "assigned"), Some(&custom), None).unwrap();
        assert_eq!(customized["customized"], true);
        assert_eq!(
            (
                &customized["tool"],
                &customized["view"],
                &customized["worktree"],
                &customized["sandbox"],
                &customized["yolo"]
            ),
            (
                &json!("codex"),
                &json!("terminal"),
                &json!(false),
                &json!(true),
                &json!(true)
            )
        );
        assert_eq!(out["source_ref"], "example/1");
        assert_eq!(out["extra_projects"], json!([]));
        assert_eq!(
            out["view"], "structured",
            "auto picks structured for an ACP tool"
        );
        crate::session::config::update_config(|c| {
            c.acp.structured_view = crate::session::config::StructuredView::Off
        })
        .unwrap();
        assert_eq!(prepared(None)["view"], "terminal");
    }

    #[test]
    #[serial_test::serial]
    fn mapping_beats_hint_and_a_stale_primary_never_promotes_an_extra() {
        let _home = crate::session::test_support::isolate_app_dir();
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for name in ["api", "web", "hinted"] {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            let path = path.to_string_lossy().into_owned();
            let scope = projects::ProjectScope::Global;
            projects::add("default", scope, Project::new(name, &path, scope), false).unwrap();
            paths.push(path);
        }
        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        let mapped = |list: &[&String]| list.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let run = |hint: Option<&str>, mapping: Option<Vec<String>>| {
            let mut i = item("a", "assigned");
            i.project = hint.map(String::from);
            prepare("default", &i, None, mapping.as_deref()).unwrap()
        };
        let names = |v: &Value| -> Vec<String> {
            v["extra_projects"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["name"].as_str().unwrap().to_string())
                .collect()
        };

        let mapping = mapped(&[&paths[0], &gone, &paths[1]]);
        let out = run(Some("hinted"), Some(mapping));
        assert_eq!(out["project"]["name"], "api", "mapping beats the hint");
        assert_eq!(names(&out), ["web"], "stale extras drop, order kept");

        let stale_primary = vec![gone.clone(), paths[1].clone()];
        let out = run(Some("hinted"), Some(stale_primary.clone()));
        assert_eq!(out["project"]["name"], "hinted", "stale primary falls back");
        assert!(names(&out).is_empty(), "an extra is never promoted");
        assert!(run(None, Some(stale_primary))["project"].is_null());
        assert!(run(None, None)["project"].is_null());
        assert_eq!(run(Some("hinted"), None)["project"]["name"], "hinted");
    }

    #[test]
    #[serial_test::serial]
    fn prepare_applies_the_template_in_place_of_the_draft_prompt() {
        let _home = crate::session::test_support::isolate_app_dir();
        let i = item("a", "assigned");
        let with = |template: Option<&str>| Preset {
            prompt: template.map(String::from),
            ..default_preset(&crate::session::config::Config::default())
        };
        let prompt = |template: Option<&str>| {
            prepare("default", &i, Some(&with(template)), None).map(|v| v["initial_prompt"].clone())
        };
        assert_eq!(prompt(None), Ok(json!("Do work")));
        assert_eq!(
            prompt(Some("Fix {repo} {nope}")),
            Ok(json!("Fix acme/widgets {nope}"))
        );
        assert_eq!(prompt(Some("")), Ok(json!("")));
        assert_eq!(prompt(Some(" \n\t")), Ok(json!("")));
        // 12-byte value, template within the stored bound: expansion is not.
        let bomb = "{repo}".repeat(MAX_INITIAL_PROMPT_BYTES / "{repo}".len());
        assert!(bomb.len() <= MAX_INITIAL_PROMPT_BYTES);
        assert_eq!(prompt(Some(&bomb)), Err(PrepareRefusal::PromptTooLong));
    }

    #[test]
    fn prepare_refuses_a_stale_item() {
        let mut stale = item("a", "assigned");
        stale.stale = true;
        assert_eq!(
            prepare("default", &stale, None, None),
            Err(PrepareRefusal::Stale)
        );
    }
}
