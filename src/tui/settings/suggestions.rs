//! Profile-scoped suggestion switches, templates and Project links.

use std::sync::mpsc::TryRecvError;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    prelude::*,
    widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap},
};
use serde_json::{json, Map, Value};

use crate::daemon::suggestions::{Mapping, MappingProject, PresetEntry, Snapshot};
use crate::tui::components::{ListPicker, ListPickerResult};
use crate::tui::dialogs::{CustomInstructionDialog, DialogResult};
use crate::tui::styles::Theme;
use crate::tui::suggestions::{ago_label, plain_line};
use crate::tui::worker::Worker;

const CHANGED: &str = "The daemon or Profile changed. Press r to reload.";
const INTERVALS: [u32; 5] = [5, 15, 30, 60, 120];

struct Data {
    snapshot: Snapshot,
    presets: Vec<PresetEntry>,
    mappings: Vec<Mapping>,
    projects: Vec<MappingProject>,
    daemon: String,
}

#[derive(Clone)]
struct Origin {
    daemon: String,
    profile: String,
}
#[derive(Clone, Copy)]
enum Endpoint {
    Prefs,
    Source,
    Fix,
    Preset,
    Mapping,
}
struct Mutation {
    endpoint: Endpoint,
    body: Value,
}
struct Request {
    profile: String,
    origin: Option<Origin>,
    mutation: Option<Mutation>,
}
struct Response {
    profile: String,
    saved: bool,
    result: Result<Data, String>,
}

fn bound(origin: Option<&Origin>, profile: &str, daemon: &str) -> Result<(), String> {
    match origin {
        Some(o) if o.profile == profile && o.daemon == daemon => Ok(()),
        _ => Err(format!("{CHANGED} Nothing saved.")),
    }
}

#[cfg(not(test))]
fn refusal(error: crate::daemon::DaemonClientError) -> String {
    use crate::daemon::{ApiErrorCode, DaemonClientError};
    match error {
        DaemonClientError::Status {
            code: Some(ApiErrorCode::ReadOnly),
            ..
        } => "This daemon is read-only. Nothing saved.".into(),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::CityhallMode),
            ..
        } => "CityHall does not allow this change. Nothing saved.".into(),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::ProfileMismatch),
            ..
        } => format!("{CHANGED} Nothing saved."),
        error @ DaemonClientError::Status { .. } => format!(
            "The daemon refused this change: {}",
            plain_line(&error.to_string())
        ),
        _ => {
            "Could not confirm whether the change was saved. Press r to reload before trying again."
                .into()
        }
    }
}

#[cfg(not(test))]
async fn execute(request: &Request, saved: &mut bool) -> Result<Data, String> {
    let located = crate::acp::client::locate_daemon()
        .await
        .map_err(|e| e.to_string())?;
    if request.mutation.is_some() {
        bound(request.origin.as_ref(), &request.profile, &located.base_url)?;
    }
    let client = located.daemon_client().map_err(|e| e.to_string())?;
    if let Some(mutation) = &request.mutation {
        let body = &mutation.body;
        match mutation.endpoint {
            Endpoint::Prefs => client.set_suggestion_prefs(body).await,
            Endpoint::Source => client.set_suggestion_source(body).await,
            Endpoint::Fix => client.run_suggestion_fix(body.clone()).await,
            Endpoint::Preset => client.set_suggestion_preset(body).await,
            Endpoint::Mapping if body["projects"].as_array().is_some_and(Vec::is_empty) => {
                client
                    .delete_suggestion_mapping(
                        Some(&request.profile),
                        body["provider_id"].as_str().unwrap_or_default(),
                        body["mapping_key"].as_str().unwrap_or_default(),
                    )
                    .await
            }
            Endpoint::Mapping => client.set_suggestion_mapping(body).await,
        }
        .map_err(refusal)?;
        *saved = true;
    }
    let snapshot = client.suggestions().await.map_err(|e| e.to_string())?;
    if snapshot.profile.as_deref() != Some(request.profile.as_str()) {
        return Err(CHANGED.into());
    }
    let presets = client
        .suggestion_presets()
        .await
        .map_err(|e| e.to_string())?;
    let mut mappings = client
        .suggestion_mappings()
        .await
        .map_err(|e| e.to_string())?;
    let projects = client
        .suggestion_projects()
        .await
        .map_err(|e| e.to_string())?;
    for item in &snapshot.items {
        if let Some(key) = &item.mapping_key {
            if !mappings
                .iter()
                .any(|m| m.provider_id == item.provider_id && m.mapping_key == *key)
            {
                mappings.push(Mapping {
                    provider_id: item.provider_id.clone(),
                    mapping_key: key.clone(),
                    projects: Vec::new(),
                });
            }
        }
    }
    mappings
        .sort_by(|a, b| (&a.mapping_key, &a.provider_id).cmp(&(&b.mapping_key, &b.provider_id)));
    Ok(Data {
        snapshot,
        presets,
        mappings,
        projects,
        daemon: located.base_url,
    })
}

fn worker() -> Worker<Request, Response> {
    #[cfg(not(test))]
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    Worker::spawn("aoe-suggestion-settings", move |request: Request| {
        #[cfg(not(test))]
        let mut saved = false;
        #[cfg(test)]
        let saved = false;
        #[cfg(not(test))]
        let result = match &runtime {
            Ok(runtime) => runtime.block_on(execute(&request, &mut saved)),
            Err(error) => Err(error.to_string()),
        };
        #[cfg(test)]
        let result = {
            drop((
                request.origin,
                request.mutation.map(|m| (m.endpoint, m.body)),
            ));
            Err("No daemon in unit tests".into())
        };
        Response {
            profile: request.profile,
            saved,
            result,
        }
    })
}

#[derive(Clone, Copy)]
enum Action {
    Note,
    Pref(&'static str),
    Refresh,
    Dismissed,
    Summary,
    Provider(usize),
    Kinds(usize),
    Template(usize),
    Mapping(usize),
    Add,
}
struct Row {
    key: String,
    label: String,
    action: Action,
    error: bool,
}
enum Choice {
    Source(usize),
    Project(usize, String),
    Clear(usize),
}
enum Overlay {
    Template(String, String, Box<CustomInstructionDialog>),
    Picker(Box<ListPicker>, Vec<(String, Choice)>),
}

pub(super) struct SuggestionsSettings {
    profile: String,
    worker: Worker<Request, Response>,
    busy: bool,
    reload: bool,
    writable: bool,
    data: Option<Data>,
    error: Option<String>,
    rows: Vec<Row>,
    selected: usize,
    kind: usize,
    scroll: usize,
    area: Rect,
    overlay: Option<Overlay>,
    dismissed: bool,
}

impl SuggestionsSettings {
    pub(super) fn new(profile: &str) -> Self {
        let mut pane = Self {
            profile: profile.into(),
            worker: worker(),
            busy: false,
            reload: true,
            writable: false,
            data: None,
            error: None,
            rows: Vec::new(),
            selected: 0,
            kind: 0,
            scroll: 0,
            area: Rect::default(),
            overlay: None,
            dismissed: false,
        };
        pane.tick();
        pane
    }

    pub(super) fn set_profile(&mut self, profile: &str) {
        if self.profile == profile {
            return;
        }
        self.profile = profile.into();
        self.data = None;
        self.rows.clear();
        self.error = None;
        self.overlay = None;
        self.writable = false;
        self.selected = 0;
        self.scroll = 0;
        self.dismissed = false;
        self.reload = true;
    }

    pub(super) fn tick(&mut self) -> bool {
        let mut changed = false;
        match self.worker.try_recv() {
            Ok(response) => {
                self.busy = false;
                changed = true;
                if response.profile == self.profile {
                    match response.result {
                        Ok(data) => {
                            let keep_draft = matches!(&self.overlay, Some(Overlay::Template(provider, criterion, _))
                                if data.snapshot.providers.iter().any(|p| p.id == *provider)
                                && data.presets.iter().any(|p| p.provider_id == *provider && p.criterion == *criterion));
                            if response.saved || !keep_draft {
                                self.overlay = None;
                            }
                            self.data = Some(data);
                            self.error = None;
                            self.writable = true;
                            self.rebuild();
                        }
                        Err(error) => {
                            tracing::warn!(target: "tui.settings", error = %error, "suggestion settings request failed");
                            if response.saved || error.starts_with(CHANGED) {
                                self.overlay = None;
                            }
                            self.writable = false;
                            self.error = Some(if response.saved {
                                format!(
                                    "Saved, but could not reload: {} Press r to reload.",
                                    plain_line(&error)
                                )
                            } else {
                                plain_line(&error)
                            });
                        }
                    }
                }
            }
            Err(TryRecvError::Disconnected) if self.busy => {
                self.busy = false;
                self.writable = false;
                self.error =
                    Some("Settings could not be loaded. Close Settings and try again.".into());
                changed = true;
            }
            _ => {}
        }
        if self.reload && !self.busy {
            self.reload = false;
            self.busy = true;
            self.worker.request(Request {
                profile: self.profile.clone(),
                origin: None,
                mutation: None,
            });
            changed = true;
        }
        changed
    }

    pub(super) fn available(&self) -> bool {
        self.data
            .as_ref()
            .is_some_and(|d| d.snapshot.providers.iter().any(|p| p.id != "builtin.agent"))
            || crate::plugin::registry()
                .active()
                .any(|p| p.manifest.runtime.is_some() && p.manifest.suggestions.is_some())
    }

    fn write(&mut self, endpoint: Endpoint, mut body: Value) {
        if self.busy || !self.writable {
            return;
        }
        let Some(data) = &self.data else {
            return;
        };
        let origin = Origin {
            daemon: data.daemon.clone(),
            profile: data.snapshot.profile.clone().unwrap_or_default(),
        };
        if let Err(error) = bound(Some(&origin), &self.profile, &data.daemon) {
            self.error = Some(error);
            return;
        }
        body["expected_profile"] = self.profile.clone().into();
        self.busy = true;
        self.worker.request(Request {
            profile: self.profile.clone(),
            origin: Some(origin),
            mutation: Some(Mutation { endpoint, body }),
        });
    }

    fn rebuild(&mut self) {
        let Some(d) = &self.data else {
            return;
        };
        let selected_key = self.rows.get(self.selected).map(|r| r.key.clone());
        let mut rows = Vec::new();
        let mut add = |key: String, label: String, action, error| {
            rows.push(Row {
                key,
                label,
                action,
                error,
            })
        };
        for (key, label, enabled) in [
            ("homepage", "Show on homepage", d.snapshot.prefs.homepage),
            ("sidebar", "Show in sidebar", d.snapshot.prefs.sidebar),
            (
                "show_source_ref",
                "Show source reference",
                d.snapshot.prefs.show_source_ref,
            ),
        ] {
            add(
                key.into(),
                format!("{label}: {}", on(enabled)),
                Action::Pref(key),
                false,
            );
        }
        add(
            "homepage-note".into(),
            "  Up to 3 suggestions between the status line and the cards.".into(),
            Action::Note,
            false,
        );
        add(
            "sidebar-note".into(),
            "  Suggested Group at the bottom of the Session list. Off by default.".into(),
            Action::Note,
            false,
        );
        add(
            "refresh".into(),
            format!(
                "Refresh every (minutes): {}",
                d.snapshot.prefs.refresh_minutes
            ),
            Action::Refresh,
            false,
        );
        add(
            "dismissed".into(),
            format!(
                "Dismissed suggestions: {} hidden for this Profile. Enter to show them.",
                d.snapshot.items.iter().filter(|i| i.dismissed).count()
            ),
            Action::Dismissed,
            false,
        );
        add(
            "templates".into(),
            format!(
                "Prompt templates: {} kinds · {} Project mappings",
                d.presets.len(),
                d.mappings.iter().filter(|m| !m.projects.is_empty()).count()
            ),
            Action::Summary,
            false,
        );
        add(
            "template-note".into(),
            "  Scroll down to edit, or press / and type template.".into(),
            Action::Note,
            false,
        );
        add(
            "providers-heading".into(),
            "Providers   Ctrl+↑/↓ reorder · Space on/off · Enter fix".into(),
            Action::Note,
            false,
        );
        for (i, provider) in d.snapshot.providers.iter().enumerate() {
            let status = if let Some(error) = &provider.error {
                format!(
                    "{}{}",
                    plain_line(error),
                    provider
                        .fix
                        .as_ref()
                        .map(|f| format!(" · Enter: {}", plain_line(&f.label)))
                        .unwrap_or_default()
                )
            } else if provider.refreshing {
                "refreshing…".into()
            } else {
                provider
                    .updated_at
                    .map(|at| {
                        format!(
                            "updated {}",
                            ago_label(crate::time::Timestamp::now().as_unix_secs() - at)
                        )
                    })
                    .unwrap_or_else(|| "not updated yet".into())
            };
            add(
                format!("provider:{}", provider.id),
                format!(
                    "{}. {}  {}  {status}{}",
                    i + 1,
                    plain_line(&provider.name),
                    on(provider.enabled),
                    if provider.uses_agent {
                        " · uses agent"
                    } else {
                        ""
                    }
                ),
                Action::Provider(i),
                provider.error.is_some(),
            );
            if !provider.sources.is_empty() {
                add(
                    format!("kinds:{}", provider.id),
                    format!(
                        "  Show: {}",
                        provider
                            .sources
                            .iter()
                            .enumerate()
                            .map(|(n, s)| format!(
                                "{}[{}] {}{}",
                                if n == self.kind { "›" } else { "" },
                                if s.enabled { "x" } else { " " },
                                plain_line(&s.label),
                                if n == self.kind { "‹" } else { "" }
                            ))
                            .collect::<Vec<_>>()
                            .join("  ")
                    ),
                    Action::Kinds(i),
                    false,
                );
            }
        }
        add(
            "template-heading".into(),
            "Prompt templates   Enter edit · Space show/hide".into(),
            Action::Note,
            false,
        );
        add(
            "template-help".into(),
            "  One per kind. Edits apply to new Sessions only.".into(),
            Action::Note,
            false,
        );
        for (i, preset) in d.presets.iter().enumerate() {
            let enabled = d
                .snapshot
                .providers
                .iter()
                .find(|p| p.id == preset.provider_id)
                .and_then(|p| p.sources.iter().find(|s| s.criterion == preset.criterion))
                .is_some_and(|s| s.enabled);
            let prompt = preset.preset.get("prompt").and_then(Value::as_str);
            let shown = prompt.or_else(|| {
                d.snapshot
                    .items
                    .iter()
                    .find(|item| {
                        item.provider_id == preset.provider_id && item.criterion == preset.criterion
                    })
                    .map(|item| item.draft.prompt.as_str())
            });
            let label = match shown {
                Some("") => "(empty prompt)".into(),
                Some(text) => plain_line(&text.chars().take(72).collect::<String>()),
                None => "(provider prompt)".into(),
            };
            let provider = d
                .snapshot
                .providers
                .iter()
                .find(|p| p.id == preset.provider_id)
                .map_or(preset.provider_id.as_str(), |p| p.name.as_str());
            add(
                format!("template:{}:{}", preset.provider_id, preset.criterion),
                format!(
                    "{} / {}  {}  {label}  {}",
                    plain_line(provider),
                    plain_line(&preset.criterion),
                    on(enabled),
                    if prompt.is_some() {
                        "edited"
                    } else {
                        "default"
                    }
                ),
                Action::Template(i),
                false,
            );
        }
        add(
            "mapping-heading".into(),
            "Project mapping   Enter change · a add".into(),
            Action::Note,
            false,
        );
        for (i, m) in d.mappings.iter().enumerate() {
            let names = m
                .projects
                .iter()
                .map(|path| {
                    plain_line(
                        d.projects
                            .iter()
                            .find(|p| p.path == *path)
                            .map_or(path.as_str(), |p| p.name.as_str()),
                    )
                })
                .collect::<Vec<_>>();
            add(
                format!("mapping:{}:{}", m.provider_id, m.mapping_key),
                format!(
                    "{} → {}",
                    plain_line(&m.mapping_key),
                    if names.is_empty() {
                        "no mapping: the dialog asks".into()
                    } else {
                        names.join(" + ")
                    }
                ),
                Action::Mapping(i),
                false,
            );
        }
        add(
            "mapping-add".into(),
            "Add mapping from a known source key…".into(),
            Action::Add,
            false,
        );
        self.selected = selected_key
            .and_then(|key| rows.iter().position(|r| r.key == key))
            .unwrap_or(self.selected.min(rows.len().saturating_sub(1)));
        self.rows = rows;
    }

    fn move_row(&mut self, up: bool) {
        let next = if up {
            (0..self.selected)
                .rev()
                .find(|&i| !matches!(self.rows[i].action, Action::Note))
        } else {
            (self.selected + 1..self.rows.len())
                .find(|&i| !matches!(self.rows[i].action, Action::Note))
        };
        if let Some(next) = next {
            self.selected = next;
            self.kind = 0;
            self.rebuild();
        }
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> bool {
        if self.has_overlay() && self.busy {
            if key.code == KeyCode::Esc {
                self.overlay = None;
            }
            return true;
        }
        if self.has_overlay()
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char('r')
        {
            self.reload = true;
            self.tick();
            return true;
        }
        if let Some(overlay) = &mut self.overlay {
            match overlay {
                Overlay::Template(_, _, dialog) => {
                    let result = dialog.handle_key(key);
                    self.finish_template(result);
                }
                Overlay::Picker(picker, _) => {
                    let result = picker.handle_key(key);
                    self.finish_picker(result);
                }
            }
            return true;
        }
        if matches!(
            key.code,
            KeyCode::Esc
                | KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::Char('[' | ']' | '{' | '}' | '?' | 'q' | '/')
        ) || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s'))
        {
            return false;
        }
        let action = self
            .rows
            .get(self.selected)
            .map_or(Action::Note, |r| r.action);
        match key.code {
            KeyCode::Char('r') if !self.busy => {
                self.reload = true;
                self.tick();
            }
            KeyCode::Up | KeyCode::Down if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Action::Provider(i) = action {
                    if let Some(d) = &self.data {
                        let j = if key.code == KeyCode::Up {
                            i.checked_sub(1)
                        } else {
                            (i + 1 < d.snapshot.providers.len()).then_some(i + 1)
                        };
                        if let Some(j) = j {
                            let mut order: Vec<_> =
                                d.snapshot.providers.iter().map(|p| p.id.clone()).collect();
                            order.swap(i, j);
                            self.write(Endpoint::Prefs, json!({"provider_order": order}));
                        }
                    }
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_row(true),
            KeyCode::Down | KeyCode::Char('j') => self.move_row(false),
            KeyCode::Left | KeyCode::Right => {
                if let Action::Kinds(i) = action {
                    let len = self.data.as_ref().unwrap().snapshot.providers[i]
                        .sources
                        .len();
                    self.kind = if key.code == KeyCode::Left {
                        self.kind.saturating_sub(1)
                    } else {
                        (self.kind + 1).min(len.saturating_sub(1))
                    };
                    self.rebuild();
                } else if matches!(action, Action::Refresh) {
                    self.activate(action, key.code);
                } else if key.code == KeyCode::Left {
                    return false;
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.activate(action, key.code),
            KeyCode::Char('a') => self.activate(Action::Add, KeyCode::Enter),
            _ => {}
        }
        true
    }

    fn activate(&mut self, action: Action, key: KeyCode) {
        if self.busy {
            return;
        }
        if matches!(action, Action::Dismissed) {
            self.dismissed = true;
            return;
        }
        if matches!(action, Action::Summary) {
            if let Some(i) = self
                .rows
                .iter()
                .position(|r| matches!(r.action, Action::Template(_)))
            {
                self.selected = i;
            }
            return;
        }
        if !self.writable {
            return;
        }
        let Some(d) = &self.data else {
            return;
        };
        match action {
            Action::Pref(field) => {
                let current = match field {
                    "homepage" => d.snapshot.prefs.homepage,
                    "sidebar" => d.snapshot.prefs.sidebar,
                    _ => d.snapshot.prefs.show_source_ref,
                };
                let mut patch = Map::new();
                patch.insert(field.into(), (!current).into());
                self.write(Endpoint::Prefs, Value::Object(patch));
            }
            Action::Refresh => {
                let i = INTERVALS
                    .iter()
                    .position(|v| *v == d.snapshot.prefs.refresh_minutes)
                    .unwrap_or(1);
                let i = if key == KeyCode::Left {
                    (i + INTERVALS.len() - 1) % INTERVALS.len()
                } else {
                    (i + 1) % INTERVALS.len()
                };
                self.write(Endpoint::Prefs, json!({"refresh_minutes": INTERVALS[i]}));
            }
            Action::Provider(i) => {
                let p = &d.snapshot.providers[i];
                if key == KeyCode::Char(' ') {
                    let mut enabled = Map::new();
                    enabled.insert(p.id.clone(), (!p.enabled).into());
                    self.write(Endpoint::Prefs, json!({"provider_enabled": enabled}));
                } else if p.fix.is_some() {
                    self.write(Endpoint::Fix, json!({"provider_id": p.id}));
                }
            }
            Action::Kinds(i) => {
                if let Some(s) = d.snapshot.providers[i].sources.get(self.kind) {
                    self.write(Endpoint::Source, json!({"provider_id": d.snapshot.providers[i].id, "criterion": s.criterion, "enabled": !s.enabled}));
                }
            }
            Action::Template(i) => {
                let p = &d.presets[i];
                let source = d
                    .snapshot
                    .providers
                    .iter()
                    .find(|provider| provider.id == p.provider_id)
                    .and_then(|provider| {
                        provider.sources.iter().find(|s| s.criterion == p.criterion)
                    });
                if key == KeyCode::Char(' ') {
                    if let Some(s) = source {
                        self.write(Endpoint::Source, json!({"provider_id": p.provider_id, "criterion": p.criterion, "enabled": !s.enabled}));
                    }
                } else {
                    let sample = d
                        .snapshot
                        .items
                        .iter()
                        .find(|item| {
                            item.provider_id == p.provider_id && item.criterion == p.criterion
                        })
                        .map(|item| (item.draft.prompt.clone(), item.variables.clone()));
                    self.overlay = Some(Overlay::Template(
                        p.provider_id.clone(),
                        p.criterion.clone(),
                        Box::new(CustomInstructionDialog::template(
                            &p.criterion,
                            p.preset
                                .get("prompt")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            source.map(|s| s.variables.clone()).unwrap_or_default(),
                            sample,
                        )),
                    ));
                }
            }
            Action::Mapping(i) => self.project_picker(i),
            Action::Add => {
                let choices: Vec<_> = d
                    .mappings
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| m.projects.is_empty())
                    .map(|(i, m)| {
                        (
                            format!(
                                "{}. {} ({})",
                                i + 1,
                                plain_line(&m.mapping_key),
                                plain_line(&m.provider_id)
                            ),
                            Choice::Source(i),
                        )
                    })
                    .collect();
                if choices.is_empty() {
                    self.error = Some("No unmapped source keys yet. Sources appear after a provider reports suggestions.".into());
                } else {
                    self.picker("Choose source key", choices);
                }
            }
            _ => {}
        }
    }

    fn picker(&mut self, title: &str, choices: Vec<(String, Choice)>) {
        let mut picker = ListPicker::new(title);
        picker.activate(choices.iter().map(|(label, _)| label.clone()).collect());
        self.overlay = Some(Overlay::Picker(Box::new(picker), choices));
    }

    fn project_picker(&mut self, i: usize) {
        let Some(d) = &self.data else {
            return;
        };
        let mapping = &d.mappings[i];
        let mut paths: Vec<_> = d.projects.iter().map(|p| p.path.clone()).collect();
        for path in &mapping.projects {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
        let mut choices: Vec<_> = paths
            .into_iter()
            .enumerate()
            .map(|(n, path)| {
                let name = d
                    .projects
                    .iter()
                    .find(|p| p.path == path)
                    .map_or(path.as_str(), |p| p.name.as_str());
                (
                    format!(
                        "{}. {} {} ({})",
                        n + 1,
                        if mapping.projects.contains(&path) {
                            "Remove"
                        } else {
                            "Add"
                        },
                        plain_line(name),
                        plain_line(&path)
                    ),
                    Choice::Project(i, path),
                )
            })
            .collect();
        if !mapping.projects.is_empty() {
            choices.push(("Remove all Project links".into(), Choice::Clear(i)));
        }
        self.picker("Projects: select to add or remove a link", choices);
    }

    fn finish_template(&mut self, result: DialogResult<Option<String>>) {
        match result {
            DialogResult::Submit(prompt) => {
                if let (Some(Overlay::Template(provider, criterion, _)), Some(d)) =
                    (&self.overlay, &self.data)
                {
                    if let Some(p) = d
                        .presets
                        .iter()
                        .find(|p| p.provider_id == *provider && p.criterion == *criterion)
                    {
                        self.write(Endpoint::Preset, prompt_patch(p, prompt));
                    }
                }
            }
            DialogResult::Cancel => self.overlay = None,
            DialogResult::Continue => {}
        }
    }

    fn finish_picker(&mut self, result: ListPickerResult) {
        if matches!(result, ListPickerResult::Continue) {
            return;
        }
        let Some(Overlay::Picker(_, choices)) = self.overlay.take() else {
            return;
        };
        let ListPickerResult::Selected(label) = result else {
            return;
        };
        let Some((_, choice)) = choices.into_iter().find(|(value, _)| *value == label) else {
            return;
        };
        let (i, path) = match choice {
            Choice::Source(i) => {
                self.project_picker(i);
                return;
            }
            Choice::Project(i, path) => (i, Some(path)),
            Choice::Clear(i) => (i, None),
        };
        let Some(d) = &self.data else {
            return;
        };
        let mapping = &d.mappings[i];
        let mut projects = mapping.projects.clone();
        if let Some(path) = path {
            if projects.contains(&path) {
                projects.retain(|p| p != &path);
            } else {
                projects.push(path);
            }
        } else {
            projects.clear();
        }
        self.write(Endpoint::Mapping, json!({"provider_id": mapping.provider_id, "mapping_key": mapping.mapping_key, "projects": projects}));
    }

    pub(super) fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme, focused: bool) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if focused { theme.accent } else { theme.border }))
            .padding(Padding::horizontal(1))
            .title(" Suggestions ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let header = if let Some(error) = &self.error {
            error.as_str()
        } else if self.busy {
            "Loading suggestion settings…"
        } else {
            "Choose sources and prompts for new Sessions. Changes save immediately for this Profile."
        };
        let height = unicode_width::UnicodeWidthStr::width(header)
            .div_ceil(inner.width.max(1) as usize)
            .clamp(1, 4)
            .min(inner.height as usize) as u16;
        frame.render_widget(
            Paragraph::new(header)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(if self.error.is_some() {
                    theme.error
                } else {
                    theme.dimmed
                })),
            Rect { height, ..inner },
        );
        self.area = Rect {
            y: inner.y.saturating_add(height + 1).min(inner.bottom()),
            height: inner.height.saturating_sub(height + 1),
            ..inner
        };
        if self.area.height > 0 {
            if self.selected < self.scroll {
                self.scroll = self.selected;
            }
            if self.selected >= self.scroll + self.area.height as usize {
                self.scroll = self.selected + 1 - self.area.height as usize;
            }
        }
        let lines: Vec<Line> = self
            .rows
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(self.area.height as usize)
            .map(|(i, r)| {
                let selected = i == self.selected && focused;
                Line::styled(
                    format!("{}{}", if selected { "› " } else { "  " }, r.label),
                    Style::default()
                        .fg(if r.error {
                            theme.error
                        } else if matches!(r.action, Action::Note) {
                            theme.dimmed
                        } else {
                            theme.text
                        })
                        .bg(if selected {
                            theme.selection
                        } else {
                            theme.background
                        }),
                )
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), self.area);
        let overlay_area = frame.area();
        match &mut self.overlay {
            Some(Overlay::Template(_, _, dialog)) => dialog.render(frame, overlay_area, theme),
            Some(Overlay::Picker(picker, _)) => picker.render(frame, overlay_area, theme),
            None => {}
        }
        if let Some(error) = self.error.as_deref().filter(|_| self.has_overlay()) {
            let banner = Rect { height, ..inner };
            frame.render_widget(Clear, banner);
            frame.render_widget(
                Paragraph::new(format!("{error} Ctrl+r reload · Esc cancel."))
                    .wrap(Wrap { trim: false })
                    .style(Style::default().fg(theme.error).bg(theme.background)),
                banner,
            );
        }
    }

    pub(super) fn handle_paste(&mut self, text: &str) {
        if self.busy {
            return;
        }
        match &mut self.overlay {
            Some(Overlay::Template(_, _, d)) => d.handle_paste(text),
            Some(Overlay::Picker(p, _)) => p.handle_paste(text),
            None => {}
        }
    }
    pub(super) fn handle_click(&mut self, col: u16, row: u16) -> bool {
        if self.has_overlay() && self.busy {
            return true;
        }
        match &mut self.overlay {
            Some(Overlay::Template(_, _, d)) => {
                if let Some(result) = d.handle_click(col, row) {
                    self.finish_template(result);
                }
                return true;
            }
            Some(Overlay::Picker(p, _)) => {
                let result = p.handle_click(col, row);
                self.finish_picker(result);
                return true;
            }
            None => {}
        }
        if !self.area.contains(Position::new(col, row)) {
            return false;
        }
        let i = self.scroll + (row - self.area.y) as usize;
        if i < self.rows.len() {
            self.selected = i;
            self.activate(self.rows[i].action, KeyCode::Enter);
        }
        true
    }
    pub(super) fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        match &mut self.overlay {
            Some(Overlay::Template(_, _, d)) => d.handle_hover(col, row),
            Some(Overlay::Picker(p, _)) => p.handle_hover(col, row),
            None => false,
        }
    }
    pub(super) fn wheel(&mut self, up: bool) -> bool {
        if self.has_overlay() {
            return true;
        }
        self.move_row(up);
        true
    }
    pub(super) fn has_overlay(&self) -> bool {
        self.overlay.is_some()
    }
    pub(super) fn take_dismissed(&mut self) -> bool {
        std::mem::take(&mut self.dismissed)
    }
    pub(super) fn search(&self, query: &str) -> Vec<(String, String)> {
        let query = query.to_lowercase();
        self.rows
            .iter()
            .filter(|r| {
                !matches!(r.action, Action::Note)
                    && (r.label.to_lowercase().contains(&query)
                        || ("template".contains(&query) && matches!(r.action, Action::Template(_))))
            })
            .map(|r| (r.key.clone(), r.label.clone()))
            .collect()
    }
    pub(super) fn jump(&mut self, key: &str) {
        if let Some(i) = self.rows.iter().position(|r| r.key == key) {
            self.selected = i;
        }
    }
    pub(super) fn hint(&self) -> &str {
        if self.busy {
            "Loading…"
        } else if self.has_overlay() {
            "Enter confirm · Ctrl+r reload · Esc cancel"
        } else {
            "↑/↓ move · Space on/off · Enter edit/fix · ←/→ kind/interval · Ctrl+↑/↓ reorder · a add · r reload"
        }
    }
}

fn on(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}
fn prompt_patch(entry: &PresetEntry, prompt: Option<String>) -> Value {
    let mut preset = entry.preset.clone();
    preset.insert("prompt".into(), prompt.map_or(Value::Null, Value::String));
    json!({"provider_id": entry.provider_id, "criterion": entry.criterion, "preset": preset})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_require_the_snapshot_daemon_and_profile() {
        let origin = Origin {
            daemon: "http://first".into(),
            profile: "work".into(),
        };
        for (origin, profile, daemon, allowed) in [
            (Some(&origin), "work", "http://first", true),
            (Some(&origin), "personal", "http://first", false),
            (Some(&origin), "work", "http://replacement", false),
            (None, "work", "http://first", false),
        ] {
            assert_eq!(bound(origin, profile, daemon).is_ok(), allowed);
        }
    }

    #[test]
    fn prompt_save_keeps_empty_text_and_other_preset_choices() {
        let entry: PresetEntry = serde_json::from_value(json!({
            "provider_id": "github", "criterion": "review", "defaults": {},
            "preset": {"agent": "omp", "view": "structured", "worktree": true,
                "sandbox": false, "yolo": false, "prompt": "old"}
        }))
        .unwrap();
        let empty = prompt_patch(&entry, Some(String::new()));
        assert_eq!(empty["preset"]["prompt"], "");
        let reset = prompt_patch(&entry, None);
        assert!(reset["preset"]["prompt"].is_null());
        for field in ["agent", "view", "worktree", "sandbox", "yolo"] {
            assert_eq!(empty["preset"][field], entry.preset[field]);
            assert_eq!(reset["preset"][field], entry.preset[field]);
        }
    }
}
