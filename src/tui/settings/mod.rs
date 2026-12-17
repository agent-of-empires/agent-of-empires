//! Settings view - configuration management UI

mod fields;
mod input;
mod render;

use tui_input::Input;

use crate::session::{
    list_profiles_for_display, load_profile_config, load_repo_config, merge_configs,
    profile_to_repo_config, repo_config_to_profile, save_repo_config, sort_profiles_for_display,
    update_app_state, update_config, update_profile_config, Config, ProfileConfig, RepoConfig,
};
use crate::tui::dialogs::CustomInstructionDialog;

pub use fields::{FieldValue, HookField, SettingField, SettingsCategory};
pub use input::SettingsAction;

/// How long the "Settings saved" toast lingers before it auto-dismisses.
const SUCCESS_MESSAGE_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// Serialize a config to JSON for change detection, so no nested config type
/// needs `PartialEq`. A failure degrades to `Null` so two failures compare equal.
fn config_to_json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

/// Bonus for matching a hit's title rather than only its description, sized to
/// dominate any per-token nucleo score so title matches always rank first.
const TITLE_MATCH_BONUS: u32 = 100_000;

/// Fuzzy-score a field against a settings-search query: every whitespace token
/// must match `title` or `full`, scores are summed, and a title match earns
/// [`TITLE_MATCH_BONUS`]. An empty query scores 0, listing fields in order.
fn fuzzy_settings_score(query: &str, title: &str, full: &str) -> Option<u32> {
    use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
    use nucleo_matcher::{Config, Matcher, Utf32Str};

    let tokens: Vec<&str> = query.split_whitespace().collect();
    if tokens.is_empty() {
        return Some(0);
    }

    let mut matcher = Matcher::new(Config::DEFAULT);
    let mut buf = Vec::new();
    let mut total: u32 = 0;
    for token in tokens {
        let atom = Atom::new(
            token,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
            false,
        );
        let title_hay = Utf32Str::new(title, &mut buf);
        if let Some(score) = atom.score(title_hay, &mut matcher) {
            total += score as u32 + TITLE_MATCH_BONUS;
            continue;
        }
        let full_hay = Utf32Str::new(full, &mut buf);
        let score = atom.score(full_hay, &mut matcher)?;
        total += score as u32;
    }
    Some(total)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsScope {
    #[default]
    Global,
    Profile,
    Repo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsFocus {
    #[default]
    Categories,
    Fields,
}

#[derive(Debug, Clone, Default)]
pub struct ListEditState {
    pub selected_index: usize,
    pub editing_item: Option<Input>,
    pub adding_new: bool,
}

/// Clickable parts of the expanded list editor, captured by render.
#[derive(Default)]
pub(super) struct ListEditHits {
    /// Item index and screen rect per visible item row.
    pub rows: Vec<(usize, ratatui::layout::Rect)>,
    /// Header actions; a click acts like pressing the key.
    pub actions: Vec<(crossterm::event::KeyCode, ratatui::layout::Rect)>,
}

impl ListEditHits {
    pub fn rects(&self) -> Vec<ratatui::layout::Rect> {
        let mut rects = crate::tui::dialogs::target_rects(&self.actions);
        rects.extend(crate::tui::dialogs::target_rects(&self.rows));
        rects
    }
}

/// A field that matched the settings-search query, plus where it lives.
#[derive(Debug, Clone)]
pub(super) struct SearchHit {
    pub category: SettingsCategory,
    /// Stable identity used to relocate the cursor on jump, since fields are
    /// rebuilt from the schema per category.
    pub field_ident: String,
    pub field_label: String,
    pub category_label: &'static str,
    /// Value snapshotted when the hit list was built. Safe because editing is
    /// frozen while the popup is open.
    pub value_display: String,
}

/// A row in the categories panel. Sections are non-interactive dividers that
/// navigation skips; `selected_category` is always the index of a `Tab` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CategoryRow {
    Section(&'static str),
    Tab(SettingsCategory),
}

impl CategoryRow {
    fn as_tab(self) -> Option<SettingsCategory> {
        match self {
            CategoryRow::Tab(c) => Some(c),
            CategoryRow::Section(_) => None,
        }
    }
}

pub struct SettingsView {
    pub(super) profile: String,

    pub(super) available_profiles: Vec<String>,

    pub(super) project_path: Option<String>,

    pub(super) repo_config: Option<RepoConfig>,

    /// Repo config as overrides relative to `resolved_base`.
    pub(super) repo_as_profile: ProfileConfig,

    /// Global + profile merged, the base that Repo scope overrides.
    pub(super) resolved_base: Config,

    pub(super) scope: SettingsScope,

    pub(super) focus: SettingsFocus,

    pub(super) categories: Vec<CategoryRow>,

    /// First visible row in the categories pane on short terminals.
    pub(super) categories_scroll_offset: usize,

    /// Always the index of a `Tab` row; navigation helpers keep it so.
    pub(super) selected_category: usize,

    pub(super) fields: Vec<SettingField>,

    pub(super) selected_field: usize,

    pub(super) global_config: Config,

    pub(super) profile_config: ProfileConfig,

    pub(super) editing_input: Option<Input>,

    pub(super) list_edit_state: Option<ListEditState>,

    pub(super) custom_instruction_dialog: Option<CustomInstructionDialog>,

    pub(super) fields_scroll_offset: u16,

    pub(super) fields_viewport_height: u16,

    /// Content width captured during render, so scroll math outside the render
    /// pass wraps descriptions the way the next frame will paint them.
    pub(super) fields_content_width: u16,

    /// Recomputed against `baseline_*`, so reverting an edit clears it.
    pub(super) has_changes: bool,

    /// The editable configs as of the last load or save.
    pub(super) baseline_global: serde_json::Value,
    pub(super) baseline_profile: serde_json::Value,
    pub(super) baseline_repo: serde_json::Value,

    pub(super) show_help: bool,

    pub(super) error_message: Option<String>,

    pub(super) success_message: Option<String>,

    /// When the success toast auto-dismisses. Errors are sticky and have none.
    pub(super) success_message_expires_at: Option<std::time::Instant>,

    /// `Some` while search is active: keys route to the query and hit list
    /// until Enter jumps or Esc closes. `None` is the idle bar.
    pub(super) search_input: Option<Input>,

    /// Hits for the current query; an empty query lists every field.
    pub(super) search_hits: Vec<SearchHit>,

    pub(super) search_selected: usize,

    /// Screen row and `search_hits` index per visible hit, captured by the
    /// popup render so click and hover need no scroll math.
    pub(super) search_hit_rows: Vec<(u16, usize)>,

    /// Popup frame, so a click inside it that misses a row is a no-op rather
    /// than a dismiss.
    pub(super) search_popup_area: ratatui::layout::Rect,

    /// Search bar, so clicking the idle bar opens search like `/`.
    pub(super) search_bar_rect: ratatui::layout::Rect,

    /// Hit rect per scope tab, so a click can switch scope.
    pub(super) scope_tab_rects: Vec<(SettingsScope, ratatui::layout::Rect)>,
    /// Hit rect per `categories` Tab row; Section dividers are skipped.
    pub(super) category_rects: Vec<(usize, ratatui::layout::Rect)>,
    /// Hit rect per visible `fields` row, empty while editing so a stray click
    /// during composition cannot reset focus.
    pub(super) field_rects: Vec<(usize, ratatui::layout::Rect)>,
    /// Fields-panel scrollbar. Zero-area when content fits, so nothing to grab.
    pub(super) scrollbar_area: ratatui::layout::Rect,
    /// Last hovered cell, kept apart from `selected_*` so the mouse never
    /// disturbs the keyboard cursor. Cleared on every keypress.
    pub(super) mouse_pos: Option<(u16, u16)>,
    /// Expanded list editor hit rects; empty while no list is open.
    pub(super) list_edit_hits: ListEditHits,
    /// Visual only: `(d)elete` acts on the selection, which the pointer must
    /// not retarget on its way to the header.
    pub(super) list_hover: crate::tui::components::hover::HoverState,

    /// The command palette's plugin manager, hosted inline in the Plugins
    /// category.
    pub(super) plugin_manager: crate::tui::dialogs::PluginManagerDialog,

    /// Plugins right pane sub-focus: `true` targets the settings fields below
    /// the manager. Tab toggles; reset when the field list rebuilds.
    pub(super) plugins_fields_focus: bool,
}

impl SettingsView {
    pub fn new(profile: &str, project_path: Option<String>) -> anyhow::Result<Self> {
        let global_config = Config::load()?;
        let profile_config = load_profile_config(profile)?;

        let repo_config = project_path
            .as_ref()
            .and_then(|p| load_repo_config(std::path::Path::new(p)).ok().flatten());

        let resolved_base = merge_configs(global_config.clone(), &profile_config);
        let repo_as_profile = repo_config
            .as_ref()
            .map(repo_config_to_profile)
            .unwrap_or_default();

        // The profile-scope cycler is a picker, so `default` sorts last.
        let mut available_profiles = match list_profiles_for_display() {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(target: "tui.settings", "Failed to list profiles: {e}");
                Vec::new()
            }
        };
        if !available_profiles.contains(&profile.to_string()) {
            available_profiles.push(profile.to_string());
            sort_profiles_for_display(&mut available_profiles);
        }

        let categories = Self::categories_for_scope(SettingsScope::Global);

        let baseline_global = config_to_json(&global_config);
        let baseline_profile = config_to_json(&profile_config);
        let baseline_repo = config_to_json(&repo_config);

        let mut view = Self {
            profile: profile.to_string(),
            available_profiles,
            project_path,
            repo_config,
            repo_as_profile,
            resolved_base,
            scope: SettingsScope::Global,
            focus: SettingsFocus::Categories,
            categories,
            categories_scroll_offset: 0,
            selected_category: 0,
            fields: Vec::new(),
            selected_field: 0,
            global_config,
            profile_config,
            editing_input: None,
            list_edit_state: None,
            custom_instruction_dialog: None,
            fields_scroll_offset: 0,
            fields_viewport_height: 0,
            fields_content_width: 0,
            has_changes: false,
            baseline_global,
            baseline_profile,
            baseline_repo,
            show_help: false,
            error_message: None,
            success_message: None,
            success_message_expires_at: None,
            search_input: None,
            search_hits: Vec::new(),
            search_selected: 0,
            search_hit_rows: Vec::new(),
            search_popup_area: ratatui::layout::Rect::default(),
            search_bar_rect: ratatui::layout::Rect::default(),
            scope_tab_rects: Vec::new(),
            category_rects: Vec::new(),
            field_rects: Vec::new(),
            scrollbar_area: ratatui::layout::Rect::default(),
            mouse_pos: None,
            list_edit_hits: ListEditHits::default(),
            list_hover: Default::default(),
            plugin_manager: crate::tui::dialogs::PluginManagerDialog::embedded(),
            plugins_fields_focus: false,
        };

        // 0 is the leading section divider; land on the first real Tab.
        view.selected_category = view.first_tab_index();
        view.rebuild_fields();
        Ok(view)
    }

    /// Shared web groups and page order, filtered only where a scope has no editable content.
    fn categories_for_scope(scope: SettingsScope) -> Vec<CategoryRow> {
        let visible = |id: &str| {
            if scope == SettingsScope::Global {
                return true;
            }
            if id == "defaults" {
                return true;
            }
            if id == "hooks" {
                return true;
            }
            if id == "profiles" {
                return scope == SettingsScope::Profile;
            }
            crate::session::config::settings_schema::schema_ref()
                .iter()
                .any(|d| {
                    crate::session::config::settings_schema::tui_page_for_descriptor(d) == Some(id)
                        && d.profile_overridable
                        && (scope != SettingsScope::Repo
                            || crate::session::config::repo_config::repo_may_override_field(
                                &d.section, &d.field,
                            ))
                })
        };
        let mut rows = Vec::new();
        for group in crate::session::config::settings_schema::SETTINGS_GROUPS {
            let section = rows.len();
            rows.push(CategoryRow::Section(group.label));
            for page in group.pages {
                if page.tui && visible(page.id) {
                    rows.push(CategoryRow::Tab(SettingsCategory::from_page(page)));
                }
            }
            if rows.len() == section + 1 {
                rows.pop();
            }
        }
        rows
    }

    /// Scope chip currently under the mouse cursor, if any. Resolved
    /// each call against the rects captured by the last render. Used
    /// for the hover highlight only; click + keyboard own the actual
    /// selection.
    pub(super) fn hovered_scope(&self) -> Option<SettingsScope> {
        let (col, row) = self.mouse_pos?;
        crate::tui::dialogs::hit(&self.scope_tab_rects, col, row)
    }

    /// Category-row index under the mouse cursor, if any.
    pub(super) fn hovered_category(&self) -> Option<usize> {
        let (col, row) = self.mouse_pos?;
        crate::tui::dialogs::hit(&self.category_rects, col, row)
    }

    /// Field-row index under the mouse cursor, if any.
    pub(super) fn hovered_field(&self) -> Option<usize> {
        let (col, row) = self.mouse_pos?;
        crate::tui::dialogs::hit(&self.field_rects, col, row)
    }

    /// The category at `selected_category`, by invariant always a
    /// `Tab` row. Falls back to the first tab in the list if the
    /// invariant is violated (e.g., an empty layout), so callers can
    /// dereference without panicking.
    pub(super) fn current_category(&self) -> SettingsCategory {
        self.categories
            .get(self.selected_category)
            .and_then(|row| row.as_tab())
            .or_else(|| self.categories.iter().find_map(|r| r.as_tab()))
            .expect("layout has at least one Tab row")
    }

    pub(super) fn rebuild_categories_for_scope(&mut self) {
        let current = self
            .categories
            .get(self.selected_category)
            .and_then(|row| row.as_tab());
        self.categories = Self::categories_for_scope(self.scope);
        self.selected_category = current
            .and_then(|category| {
                self.categories
                    .iter()
                    .position(|r| *r == CategoryRow::Tab(category))
            })
            .unwrap_or_else(|| self.first_tab_index());
    }

    /// First selectable row in `self.categories`. Section dividers are
    /// not selectable, so the initial cursor and post-rebuild fallback
    /// must land on a `Tab`. Layout always starts with a section
    /// header so the answer is typically `1`, but this is computed
    /// rather than hard-coded.
    pub(super) fn first_tab_index(&self) -> usize {
        self.categories
            .iter()
            .position(|r| matches!(r, CategoryRow::Tab(_)))
            .unwrap_or(0)
    }

    /// The `(scope, base, overrides)` triple `build_fields_for_category`
    /// needs for the current scope tab. Repo scope edits repo overrides
    /// relative to the resolved global+profile base and applies the repo
    /// override policy.
    fn field_build_inputs(&self) -> (SettingsScope, &Config, &ProfileConfig) {
        match self.scope {
            SettingsScope::Global => (
                SettingsScope::Global,
                &self.global_config,
                &self.profile_config,
            ),
            SettingsScope::Profile => (
                SettingsScope::Profile,
                &self.global_config,
                &self.profile_config,
            ),
            SettingsScope::Repo => (
                SettingsScope::Repo,
                &self.resolved_base,
                &self.repo_as_profile,
            ),
        }
    }

    /// Rebuild the fields list based on current category and scope
    pub(super) fn rebuild_fields(&mut self) {
        let category = self.current_category();
        let (scope_for_fields, global_ref, profile_ref) = self.field_build_inputs();
        let built =
            fields::build_fields_for_category(category, scope_for_fields, global_ref, profile_ref);
        self.fields = built;
        // Master-detail on the Plugins tab: the fields pane tracks the
        // manager's selected plugin, so only that plugin's settings render
        // beneath the list (moving the list selection swaps the pane).
        if category == SettingsCategory::PLUGINS {
            let selected = self.plugin_manager.selected().map(|p| p.id.clone());
            self.fields.retain(|f| {
                f.schema_section()
                    .and_then(crate::session::config::settings_schema::section_plugin_id)
                    == selected.as_deref()
            });
        }
        if self.selected_field >= self.fields.len() {
            self.selected_field = 0;
        }
        self.fields_scroll_offset = 0;
        // With no fields there is no pane to sub-focus; otherwise keep the
        // Plugins sub-focus where the user left it (a save or plugin mutation
        // rebuilds this list and must not yank focus back to the manager).
        if self.fields.is_empty() {
            self.plugins_fields_focus = false;
        }
        // If the (clamped) selected_field landed on a non-interactive
        // section divider, advance to the next real field so the user
        // never sees the cursor parked on a heading.
        self.snap_to_interactive_field_forward();
    }

    /// Re-sync the in-memory `plugins` config after the embedded manager
    /// mutated it on disk (enable/disable/install/update/uninstall write
    /// immediately and reload the registry). Without this, a later settings
    /// save would write the stale `plugins` table and clobber the change.
    /// Only the `plugins` subtree is touched, so unrelated unsaved edits stay
    /// flagged.
    pub(super) fn resync_after_plugin_mutation(&mut self) {
        let Ok(disk) = Config::load() else {
            return;
        };
        // The user may hold unsaved staged edits (a staged toggle, an edited
        // plugin setting) while a lifecycle operation rewrites plugin config
        // on disk. Re-apply the staged diff (staged vs old baseline) on top
        // of the fresh disk state so those edits survive the resync. The
        // merge is per field: only the user-editable fields (`enabled`,
        // `settings`) carry staged diffs; the lifecycle-owned fields
        // (`source`, `grant`, `dismissed_update`) always take the disk value,
        // so a staged toggle can never wipe a grant the operation just wrote.
        let old_baseline: std::collections::BTreeMap<String, crate::session::PluginConfig> = self
            .baseline_global
            .get("plugins")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let editor = if self.editing_input.is_some() || self.list_edit_state.is_some() {
            self.fields.get(self.selected_field).map(|field| {
                let owner = field
                    .schema_section()
                    .and_then(crate::session::config::settings_schema::section_plugin_id);
                let valid = owner.is_none_or(|id| {
                    crate::plugin::registry::is_builtin_id(id)
                        || old_baseline
                            .get(id)
                            .zip(disk.plugins.get(id))
                            .is_some_and(|(base, current)| same_plugin_lifecycle(base, current))
                });
                (field.ident(), valid)
            })
        } else {
            None
        };
        let staged = std::mem::take(&mut self.global_config.plugins);
        let baseline_val = serde_json::to_value(&disk.plugins);
        self.global_config.plugins = merge_staged_plugins(&old_baseline, &staged, disk.plugins);
        if let (Some(obj), Ok(plugins_val)) = (self.baseline_global.as_object_mut(), baseline_val) {
            obj.insert("plugins".to_string(), plugins_val);
        }
        self.recompute_dirty();
        // An install/uninstall/re-approve changes the active plugin set, and
        // with it the virtual `plugin:<id>` settings sections; rebuild so the
        // fields pane under the manager tracks it.
        self.rebuild_fields();
        if let Some((identity, valid)) = editor {
            if let Some(index) = valid
                .then(|| {
                    self.fields
                        .iter()
                        .position(|field| field.ident() == identity)
                })
                .flatten()
            {
                self.selected_field = index;
            } else {
                self.editing_input = None;
                self.list_edit_state = None;
            }
        }
    }

    /// Advance `selected_field` to the first interactive field
    /// (`!is_section_header`) at or after the current index. Used
    /// after a category change so we don't land on a non-editable
    /// section divider when the new tab happens to begin with one.
    pub(super) fn snap_to_interactive_field_forward(&mut self) {
        let mut idx = self.selected_field;
        while idx < self.fields.len() && self.fields[idx].is_section_header() {
            idx += 1;
        }
        if idx < self.fields.len() {
            self.selected_field = idx;
        }
    }

    /// Switch to a different profile, reloading its config from disk
    pub(super) fn switch_profile(&mut self, new_profile: &str) -> anyhow::Result<()> {
        self.profile = new_profile.to_string();
        self.profile_config = load_profile_config(new_profile)?;
        self.baseline_profile = config_to_json(&self.profile_config);
        self.resolved_base = merge_configs(self.global_config.clone(), &self.profile_config);
        self.repo_as_profile = self
            .repo_config
            .as_ref()
            .map(repo_config_to_profile)
            .unwrap_or_default();
        self.rebuild_fields();
        Ok(())
    }

    /// Content-space top and height of the selected field.
    fn selected_field_span(&self) -> (u16, u16) {
        let mut y = 0u16;
        for (i, field) in self.fields.iter().enumerate() {
            let h = self.field_height(field, i);
            if i == self.selected_field {
                return (y, h);
            }
            y += h + 1; // +1 spacing
        }
        (y, 0)
    }

    /// Ensure the selected field is visible within the given viewport height.
    /// Call this after changing `selected_field`. A field taller than the
    /// viewport shows from its top, so its label stays in view.
    pub(super) fn ensure_field_visible(&mut self, viewport_height: u16) {
        let (selected_y, selected_h) = self.selected_field_span();
        let field_bottom = selected_y + selected_h;
        if selected_y < self.fields_scroll_offset || selected_h > viewport_height {
            self.fields_scroll_offset = selected_y;
        } else if field_bottom > self.fields_scroll_offset + viewport_height {
            self.fields_scroll_offset = field_bottom.saturating_sub(viewport_height);
        }
    }

    /// Scroll one line through a selected field taller than the viewport,
    /// so the keyboard reaches all of it before Up/Down leaves it. Returns
    /// false when the panel has no field rows, the field fits, or its edge in
    /// that direction is in view.
    pub(super) fn scroll_within_selected_field(&mut self, up: bool) -> bool {
        let viewport = self.fields_viewport_height;
        let (top, height) = self.selected_field_span();
        // Every field is at least one row, so an empty panel would scroll forever.
        if viewport == 0 || height <= viewport {
            return false;
        }
        // The wheel or scrollbar moved the view off the field: reveal it first.
        let offset = self.fields_scroll_offset;
        if offset >= top + height || offset + viewport <= top {
            self.ensure_field_visible(viewport);
            return true;
        }
        if up && self.fields_scroll_offset > top {
            self.fields_scroll_offset -= 1;
            return true;
        }
        if !up && self.fields_scroll_offset + viewport < top + height {
            self.fields_scroll_offset += 1;
            return true;
        }
        false
    }

    /// Scroll the selected field's open editor into view: a text or number
    /// editor's value row, or an open list's header through its selected item
    /// (its add prompt while adding).
    pub(super) fn reveal_selected_field_value(&mut self) {
        let Some(field) = self.fields.get(self.selected_field) else {
            return;
        };
        let (top, height) = self.selected_field_span();
        let header = top + 1 + self.description_height(&field.description);
        let (start, end) = match (&field.value, &self.list_edit_state) {
            (FieldValue::List(_), Some(state)) if !state.adding_new => {
                (header, header + 2 + state.selected_index as u16)
            }
            _ => ((top + height).saturating_sub(1), top + height),
        };
        let viewport = self.fields_viewport_height;
        // When the header and selected item cannot both fit, the item wins.
        let start = if end - start > viewport {
            end - 1
        } else {
            start
        };
        if start < self.fields_scroll_offset {
            self.fields_scroll_offset = start;
        } else if end > self.fields_scroll_offset + viewport {
            self.fields_scroll_offset = end.saturating_sub(viewport);
        }
    }

    /// Bring the selected field back into view after it shrinks, keeping the
    /// offset in range.
    pub(super) fn clamp_fields_scroll(&mut self) {
        self.fields_scroll_offset = self.fields_scroll_offset.min(self.max_fields_scroll());
        self.ensure_field_visible(self.fields_viewport_height);
    }

    /// Total height of all field rows plus inter-row spacing, in the same
    /// content-space units the render pass and `ensure_field_visible` use.
    /// Depends on `fields_content_width` (set at render) for description
    /// wrapping, so it matches what the next frame paints.
    fn fields_content_height(&self) -> u16 {
        let mut total = 0u16;
        for (i, field) in self.fields.iter().enumerate() {
            if i > 0 {
                total += 1; // spacing between fields
            }
            total += self.field_height(field, i);
        }
        total
    }

    /// Largest valid `fields_scroll_offset`: everything past this would
    /// scroll blank space below the last field into view.
    fn max_fields_scroll(&self) -> u16 {
        self.fields_content_height()
            .saturating_sub(self.fields_viewport_height)
    }

    /// Whether the help overlay or instruction editor covers the panels, so
    /// wheel and scrollbar input must not move the fields behind it.
    pub(super) fn has_overlay(&self) -> bool {
        self.show_help || self.custom_instruction_dialog.is_some()
    }

    /// Move the fields viewport by the wheel. `up` scrolls toward the top.
    /// When the search popup is open the wheel drives its ranked-hit
    /// cursor instead, matching the Up/Down keys. Returns true when
    /// something changed so the caller can redraw.
    ///
    /// The wheel scrolls the fields panel wherever the cursor sits in the
    /// takeover, including over the categories panel: that panel is a
    /// short List with no scroll offset of its own, so there is nothing
    /// else a wheel there could reasonably move.
    pub fn handle_wheel_scroll(&mut self, up: bool) -> bool {
        // One content line per wheel notch: field rows have varying
        // heights (label + wrapped description + spacing), so a bigger
        // step lands mid-row and reads as jumpy. Line granularity keeps
        // the panel gliding.
        const STEP: u16 = 1;
        if self.has_overlay() {
            return false;
        }
        if self.search_input.is_some() {
            if up {
                if self.search_selected > 0 {
                    self.search_selected -= 1;
                    return true;
                }
            } else if self.search_selected + 1 < self.search_hits.len() {
                self.search_selected += 1;
                return true;
            }
            return false;
        }
        let next = if up {
            self.fields_scroll_offset.saturating_sub(STEP)
        } else {
            self.fields_scroll_offset
                .saturating_add(STEP)
                .min(self.max_fields_scroll())
        };
        if next == self.fields_scroll_offset {
            return false;
        }
        self.fields_scroll_offset = next;
        true
    }

    /// Whether `(col, row)` lands on the fields-panel scrollbar. False
    /// when nothing overflows (the bar isn't drawn, so its rect is empty).
    /// The grab zone is widened one column left of the 1-cell bar; that
    /// column is block padding (empty), so it's a free hit that makes the
    /// bar easier to grab without stealing clicks from the field controls
    /// further left.
    pub fn hit_scrollbar(&self, col: u16, row: u16) -> bool {
        let bar = self.scrollbar_area;
        if bar.width == 0 || self.has_overlay() {
            return false;
        }
        let left = bar.x.saturating_sub(1);
        col >= left && col <= bar.x && row >= bar.y && row < bar.y.saturating_add(bar.height)
    }

    /// Map a screen `row` on the scrollbar track to a scroll offset and
    /// apply it, so a grab-drag on the bar moves the viewport. The top of
    /// the track is offset 0; the bottom is `max_fields_scroll`. Returns
    /// true when the offset changed.
    pub fn scrollbar_drag_to_row(&mut self, row: u16) -> bool {
        let bar = self.scrollbar_area;
        let max = self.max_fields_scroll();
        if bar.height == 0 || max == 0 {
            return false;
        }
        let rel = row.saturating_sub(bar.y).min(bar.height.saturating_sub(1));
        let denom = bar.height.saturating_sub(1).max(1) as u32;
        let offset = ((rel as u32 * max as u32) / denom).min(max as u32) as u16;
        if offset == self.fields_scroll_offset {
            return false;
        }
        self.fields_scroll_offset = offset;
        true
    }

    /// Apply the current field values back to the configs
    pub(super) fn apply_field_to_config(&mut self, field_index: usize) {
        if field_index >= self.fields.len() {
            return;
        }

        let field = &self.fields[field_index];
        let is_telemetry = field.ident() == "telemetry.enabled";

        match self.scope {
            SettingsScope::Global | SettingsScope::Profile => {
                fields::apply_field_to_config(
                    field,
                    self.scope,
                    &mut self.global_config,
                    &mut self.profile_config,
                );
                // Editing the telemetry toggle counts as responding to the
                // opt-in prompt, so the one-time standalone consent popup
                // never re-appears for a user who already made a choice here.
                if is_telemetry {
                    self.global_config.app_state.has_responded_to_telemetry = true;
                }
            }
            SettingsScope::Repo => {
                // Use Profile logic but against resolved_base and repo_as_profile
                fields::apply_field_to_config(
                    field,
                    SettingsScope::Profile,
                    &mut self.resolved_base,
                    &mut self.repo_as_profile,
                );
                // Sync back to repo_config
                self.repo_config = Some(profile_to_repo_config(&self.repo_as_profile));
            }
        }
        self.recompute_dirty();
    }

    /// Recompute `has_changes` by diffing the live configs against the
    /// baselines. Editing a field and reverting it leaves the configs
    /// byte-identical to the last save, so this clears the flag instead of
    /// leaving a phantom "unsaved changes" warning (issue #2083).
    pub(super) fn recompute_dirty(&mut self) {
        self.has_changes = config_to_json(&self.global_config) != self.baseline_global
            || config_to_json(&self.profile_config) != self.baseline_profile
            || config_to_json(&self.repo_config) != self.baseline_repo;
    }

    /// Confirms a save once the Daemon has acknowledged its consent change. A view opened
    /// while the change was in flight read the old value, so an unedited toggle adopts the
    /// saved one.
    pub(in crate::tui) fn consent_saved(&mut self) {
        let baseline = self
            .baseline_global
            .pointer("/telemetry/enabled")
            .and_then(serde_json::Value::as_bool);
        let saved = crate::session::get_telemetry_settings().enabled;
        if baseline == Some(self.global_config.telemetry.enabled)
            && self.global_config.telemetry.enabled != saved
        {
            self.global_config.telemetry.enabled = saved;
            if let Some(slot) = self.baseline_global.pointer_mut("/telemetry/enabled") {
                *slot = saved.into();
            }
            self.rebuild_fields();
            self.recompute_dirty();
        }
        self.success_message = Some("Settings saved".to_string());
        self.success_message_expires_at = Some(std::time::Instant::now() + SUCCESS_MESSAGE_TTL);
    }

    /// A telemetry change the Daemon did not save: show why and put the toggle back.
    pub(in crate::tui) fn consent_not_saved(&mut self, message: String) {
        let saved = crate::session::get_telemetry_settings().enabled;
        self.global_config.telemetry.enabled = saved;
        if let Some(slot) = self.baseline_global.pointer_mut("/telemetry/enabled") {
            *slot = saved.into();
        }
        self.rebuild_fields();
        self.recompute_dirty();
        self.success_message = None;
        self.success_message_expires_at = None;
        self.error_message = Some(message);
    }

    /// Adopt the live configs as the new baseline and mark the view clean.
    /// Called after a save or a reload, when on-disk state matches memory.
    pub(super) fn snapshot_baseline(&mut self) {
        self.baseline_global = config_to_json(&self.global_config);
        self.baseline_profile = config_to_json(&self.profile_config);
        self.baseline_repo = config_to_json(&self.repo_config);
        self.has_changes = false;
    }

    /// Save the current configuration
    pub fn save(&mut self) -> anyhow::Result<()> {
        // Validate all fields before saving. Prefix the field's label so the
        // message points at the offending setting instead of a bare reason
        // like "expected a string" with no clue which row it came from
        // (issue #2083).
        for field in &self.fields {
            if let Err(e) = field.validate() {
                self.error_message = Some(format!("{}: {e}", field.label));
                return Ok(());
            }
        }

        let mut accepted_toggles = Vec::new();
        let mut consent_pending = false;
        match self.scope {
            SettingsScope::Global => {
                // Saving the Telemetry page counts as answering the opt-in
                // prompt even if the toggle was left untouched, so the one-time
                // standalone popup doesn't reappear for someone who reviewed it
                // here and chose to leave it off.
                if self.current_category() == SettingsCategory::USAGE_DATA {
                    self.global_config.app_state.has_responded_to_telemetry = true;
                }
                let has_responded_to_telemetry =
                    self.global_config.app_state.has_responded_to_telemetry;
                // Write back only the leaves the user actually edited, diffed
                // against the snapshot taken when this view opened, rather than
                // the whole in-memory `Config`. `update_config` hands us a
                // fresh on-disk load; overwriting it wholesale with a snapshot
                // captured at open would revert anything another process (an
                // `aoe serve` PATCH, a second `aoe`, a hand edit) wrote to an
                // unrelated field while the pane sat open, which is the same
                // clobber the removed `save_config` caused.
                let mut edited = config_to_json(&self.global_config);
                let baseline = self.baseline_global.clone();
                // The Daemon owns consent, so the toggle is sent to it, never written here.
                let consent = self.global_config.telemetry.enabled;
                let consent_changed =
                    edited.pointer("/telemetry/enabled") != baseline.pointer("/telemetry/enabled");
                if let (Some(slot), Some(saved)) = (
                    edited.pointer_mut("/telemetry/enabled"),
                    baseline.pointer("/telemetry/enabled"),
                ) {
                    *slot = saved.clone();
                }
                let baseline_plugins: std::collections::BTreeMap<
                    String,
                    crate::session::PluginConfig,
                > = serde_json::from_value(
                    baseline
                        .get("plugins")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({})),
                )?;
                let staged_plugins = self.global_config.plugins.clone();
                let plugin_edits = staged_plugins.iter().any(|(id, edited)| {
                    let default = crate::session::PluginConfig::default();
                    let base = baseline_plugins.get(id).unwrap_or(&default);
                    edited.enabled != base.enabled || edited.settings != base.settings
                });
                // Cooperating writers always take plugin exclusion before config.
                // Busy refusal leaves the staged view and baseline untouched.
                let _operation = if plugin_edits {
                    Some(crate::plugin::install::begin_operation()?)
                } else {
                    None
                };
                self.global_config = update_config(|c| -> anyhow::Result<Config> {
                    let before = serde_json::to_value(&c.plugins)?;
                    let plugins =
                        merge_staged_plugins(&baseline_plugins, &staged_plugins, c.plugins.clone());
                    let mut fresh = serde_json::to_value(&*c)?;
                    let mut baseline = baseline.clone();
                    let mut edited = edited.clone();
                    for value in [&mut fresh, &mut baseline, &mut edited] {
                        if let Some(object) = value.as_object_mut() {
                            object.remove("plugins");
                        }
                    }
                    crate::session::config::settings_schema::apply_changed_leaves(
                        &mut fresh, &baseline, &edited,
                    );
                    let mut merged: Config = serde_json::from_value(fresh)?;
                    merged.plugins = plugins;
                    accepted_toggles = plugin_enabled_changes(
                        Some(&before),
                        &Some(serde_json::to_value(&merged.plugins)?),
                    );
                    *c = merged;
                    Ok(c.clone())
                })??;
                drop(_operation);
                // `app_state` lives in state.toml now (not persisted by
                // `update_config`); only write it when this save actually
                // flipped it, so an already-true flag on disk is never
                // clobbered back to false by an unrelated global save.
                if has_responded_to_telemetry {
                    update_app_state(|state| {
                        state.has_responded_to_telemetry = true;
                    })?;
                }
                if consent_changed {
                    self.global_config.telemetry.enabled = consent;
                    crate::tui::telemetry::set_consent(consent);
                    consent_pending = true;
                }
                self.resolved_base =
                    merge_configs(self.global_config.clone(), &self.profile_config);
                // Persist + live-apply the logging filter so a running
                // `aoe serve` daemon (and its structured view runners) pick up the
                // change without a restart. No-ops when no controller is
                // installed (TUI-only process).
                if let Ok(app_dir) = crate::session::get_app_dir() {
                    crate::logging::apply_persisted_config(
                        &self.global_config.logging.default_level,
                        &self.global_config.logging.targets,
                        &app_dir,
                    );
                }
            }
            SettingsScope::Profile => {
                // Same changed-leaves write-back as the global scope: a whole-struct
                // save would revert edits another writer made while this pane was open.
                let edited = config_to_json(&self.profile_config);
                let baseline = self.baseline_profile.clone();
                self.profile_config = update_profile_config(&self.profile, |p| {
                    let mut fresh = serde_json::to_value(&*p)?;
                    crate::session::config::settings_schema::apply_changed_leaves(
                        &mut fresh, &baseline, &edited,
                    );
                    *p = serde_json::from_value(fresh)?;
                    Ok(p.clone())
                })?;
                // Show what is on disk, including other writers' edits merged in.
                self.resolved_base =
                    merge_configs(self.global_config.clone(), &self.profile_config);
                self.rebuild_fields();
            }
            SettingsScope::Repo => {
                if let (Some(ref project_path), Some(ref repo_config)) =
                    (&self.project_path, &self.repo_config)
                {
                    save_repo_config(std::path::Path::new(project_path), repo_config)?;
                }
            }
        }

        // Plugin enable/disable lives in `config.plugins`. When that subtree
        // changed, reload the registry so the save takes effect live (a
        // disabled plugin drops from the active set). Compared against the
        // still-old baseline before snapshotting. Mirrors what the immediate
        // `aoe plugin enable/disable` CLI path does. A running daemon's
        // workers are nudged too (best-effort, fire-and-forget): the save
        // wrote config wholesale, which a daemon never watches.
        if self.scope == SettingsScope::Global {
            let now_plugins = serde_json::to_value(&self.global_config.plugins).ok();
            if now_plugins.as_ref() != self.baseline_global.get("plugins") {
                crate::plugin::reload_registry();
                // The active set changed, so the virtual `plugin:<id>`
                // settings sections may have too.
                self.rebuild_fields();
                if !accepted_toggles.is_empty() {
                    crate::plugin::install::nudge_daemon_enabled(accepted_toggles);
                }
            }
        }

        // The just-written state is the new clean baseline.
        self.snapshot_baseline();
        if consent_pending || crate::tui::telemetry::consent_in_flight() {
            // Held until the Daemon answers; see `consent_saved` and `consent_not_saved`.
            self.success_message = Some("Saving telemetry setting…".to_string());
            self.success_message_expires_at = None;
        } else {
            self.consent_saved();
        }
        self.error_message = None;
        Ok(())
    }

    /// Drop the transient "Settings saved" toast once its window passes, so it
    /// fades even when the user leaves the keyboard idle. Returns whether the
    /// toast was cleared so the caller can request a redraw. Errors are sticky
    /// (no expiry) and clear only on the next keypress.
    pub fn tick_status(&mut self) -> bool {
        // Poll the embedded plugin manager's in-flight discovery / update /
        // install / uninstall task so its results land without waiting for the
        // next keypress. A completed lifecycle operation rewrote plugin config
        // on disk; resync right away so this view's staged copy (and the dirty
        // marker) never lags a keypress behind.
        let plugin_changed = self.plugin_manager.tick();
        if plugin_changed && self.plugin_manager.take_mutated() {
            self.resync_after_plugin_mutation();
        }
        let toast_changed = match self.success_message_expires_at {
            Some(expires_at) if std::time::Instant::now() >= expires_at => {
                self.success_message = None;
                self.success_message_expires_at = None;
                true
            }
            _ => false,
        };
        plugin_changed || toast_changed
    }

    /// Open the settings search: the permanent bar becomes the query
    /// input and the jump popup lists the hits beneath it. Builds the
    /// initial hit list (empty query lists every interactive field
    /// across every visible category) and parks the cursor at the top
    /// so Enter on an empty search picks the first hit instead of
    /// doing nothing.
    pub(super) fn open_search(&mut self) {
        self.search_input = Some(Input::default());
        self.search_selected = 0;
        self.recompute_search_hits();
    }

    /// Close the search popup without changing the selected
    /// category/field. Keeps the caller's edit context (focus, scope,
    /// scroll) intact; the bar returns to its idle placeholder.
    pub(super) fn close_search(&mut self) {
        self.search_input = None;
        self.search_hits.clear();
        self.search_selected = 0;
    }

    /// Rebuild `search_hits` from the current `search_input` query.
    /// Iterates every visible category for the current scope, calls
    /// the same `build_fields_for_category` the main panel uses, and
    /// keeps fields where every whitespace-separated query token
    /// fuzzy-matches the category label + field label + description.
    /// Hits are ranked best-match-first (title matches above
    /// description-only mentions); empty query keeps every interactive
    /// field in natural order. Section-header rows are always skipped
    /// because the user can't jump to them.
    pub(super) fn recompute_search_hits(&mut self) {
        let query = self
            .search_input
            .as_ref()
            .map(|i| i.value().to_string())
            .unwrap_or_default();

        let (scope_for_fields, global_ref, profile_ref) = self.field_build_inputs();

        let tokens: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut scored: Vec<(SearchHit, (u32, bool))> = Vec::new();
        for category in self.categories.iter().filter_map(|r| r.as_tab()) {
            let label = category.label().to_lowercase();
            let names_tab = tokens.iter().any(|t| label.starts_with(t.as_str()));
            let fields = fields::build_fields_for_category(
                category,
                scope_for_fields,
                global_ref,
                profile_ref,
            );
            for field in fields {
                if field.is_section_header() {
                    continue;
                }
                // The category label is part of the title so "sandbox" matches every
                // field on the Sandbox tab; `names_tab` wins them any score tie.
                let title = format!("{} {}", category.label(), field.label);
                let full = format!("{} {}", title, field.description);
                let Some(score) = fuzzy_settings_score(&query, &title, &full) else {
                    continue;
                };
                scored.push((
                    SearchHit {
                        category,
                        field_ident: field.ident(),
                        field_label: field.label.clone(),
                        category_label: category.label(),
                        value_display: field.display_value(),
                    },
                    (score, names_tab),
                ));
            }
        }

        // Stable sort descending: ties (and the empty query, where every field
        // scores 0) keep their natural (category, field) order.
        scored.sort_by_key(|(_, rank)| std::cmp::Reverse(*rank));
        self.search_hits = scored.into_iter().map(|(hit, _)| hit).collect();
        if self.search_selected >= self.search_hits.len() {
            self.search_selected = self.search_hits.len().saturating_sub(1);
        }
    }

    /// Jump to the currently-selected search hit: switch to its
    /// category, rebuild fields for the new category, position the
    /// field cursor on the matching key, and close the popup.
    /// No-op when the hit list is empty (Enter on a query with no
    /// matches stays in search so the user can correct the query).
    pub(super) fn jump_to_selected_search_hit(&mut self) {
        let Some(hit) = self.search_hits.get(self.search_selected).cloned() else {
            return;
        };
        if let Some(idx) = self
            .categories
            .iter()
            .position(|r| *r == CategoryRow::Tab(hit.category))
        {
            self.selected_category = idx;
        }
        self.rebuild_fields();
        // A hit inside the Plugins category belongs to one plugin's virtual
        // section: select that plugin's manager row first, then rebuild so
        // the master-detail filter keeps the target field.
        if self.current_category() == SettingsCategory::PLUGINS
            && self
                .plugin_manager
                .select_plugin_owning_ident(&hit.field_ident)
        {
            self.rebuild_fields();
        }
        if let Some(idx) = self
            .fields
            .iter()
            .position(|f| f.ident() == hit.field_ident)
        {
            self.selected_field = idx;
            self.ensure_field_visible(self.fields_viewport_height);
        }
        self.focus = SettingsFocus::Fields;
        // A hit inside the Plugins category targets a plugin settings field,
        // not the manager pane above it: give the field list the sub-focus so
        // the jump lands on an editable row.
        self.plugins_fields_focus = self.current_category() == SettingsCategory::PLUGINS;
        self.close_search();
    }
}

fn same_plugin_lifecycle(
    base: &crate::session::PluginConfig,
    current: &crate::session::PluginConfig,
) -> bool {
    current.source == base.source && current.dev == base.dev && current.grant == base.grant
}

/// Merge only settings-owned plugin leaves. Source, dev and the complete
/// grant are conservative identity evidence, not an unconditional ABA token.
fn merge_staged_plugins(
    baseline: &std::collections::BTreeMap<String, crate::session::PluginConfig>,
    staged: &std::collections::BTreeMap<String, crate::session::PluginConfig>,
    mut fresh: std::collections::BTreeMap<String, crate::session::PluginConfig>,
) -> std::collections::BTreeMap<String, crate::session::PluginConfig> {
    for (id, edited) in staged {
        let default = crate::session::PluginConfig::default();
        let base = baseline.get(id).unwrap_or(&default);
        if edited.enabled == base.enabled && edited.settings == base.settings {
            continue;
        }
        let builtin = crate::plugin::registry::is_builtin_id(id);
        if !builtin {
            let Some(current) = fresh.get(id) else {
                continue;
            };
            if !baseline.contains_key(id) || !same_plugin_lifecycle(base, current) {
                continue;
            }
        }
        let current = fresh.entry(id.clone()).or_default();
        if edited.enabled != base.enabled {
            current.enabled = edited.enabled;
        }
        let mut settings =
            serde_json::to_value(&current.settings).expect("TOML settings serialize");
        crate::session::config::settings_schema::apply_changed_leaves(
            &mut settings,
            &serde_json::to_value(&base.settings).expect("TOML settings serialize"),
            &serde_json::to_value(&edited.settings).expect("TOML settings serialize"),
        );
        current.settings = serde_json::from_value(settings).expect("merged TOML settings");
    }
    fresh
}

/// Report accepted enabled changes; removal is not an implicit enable.
fn plugin_enabled_changes(
    before: Option<&serde_json::Value>,
    after: &Option<serde_json::Value>,
) -> Vec<(String, bool)> {
    fn enabled_map(value: Option<&serde_json::Value>) -> std::collections::BTreeMap<String, bool> {
        value
            .and_then(|v| v.as_object())
            .map(|map| {
                map.iter()
                    .map(|(id, cfg)| {
                        let enabled = cfg.get("enabled").and_then(|e| e.as_bool()).unwrap_or(true);
                        (id.clone(), enabled)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    let old = enabled_map(before);
    let new = enabled_map(after.as_ref());
    let mut changes = Vec::new();
    for (id, enabled) in &new {
        if old.get(id).copied().unwrap_or(true) != *enabled {
            changes.push((id.clone(), *enabled));
        }
    }
    changes
}

#[cfg(test)]
mod plugin_enabled_changes_tests {
    use super::plugin_enabled_changes;
    use serde_json::json;

    #[test]
    fn reports_only_the_toggles() {
        // (before, after, expected changes). An id absent from `before`
        // counts as enabled, so only a fresh disable is a change; an id
        // dropped from `after` reverts to enabled.
        let cases: &[(
            Option<serde_json::Value>,
            serde_json::Value,
            Vec<(&str, bool)>,
        )] = &[
            (
                Some(json!({
                    "a": { "enabled": true },
                    "b": { "enabled": false },
                    "c": { "enabled": true, "settings": { "k": 1 } },
                })),
                json!({
                    "a": { "enabled": false },
                    "b": { "enabled": false },
                    "c": { "enabled": true, "settings": { "k": 2 } },
                }),
                vec![("a", false)],
            ),
            (
                None,
                json!({ "fresh-off": { "enabled": false }, "fresh-on": { "enabled": true } }),
                vec![("fresh-off", false)],
            ),
            (
                Some(json!({ "gone": { "enabled": false } })),
                json!({}),
                vec![],
            ),
        ];
        for (before, after, want) in cases {
            let want: Vec<(String, bool)> =
                want.iter().map(|(id, on)| (id.to_string(), *on)).collect();
            assert_eq!(
                plugin_enabled_changes(before.as_ref(), &Some(after.clone())),
                want
            );
        }
    }
}

#[cfg(test)]
mod categories_for_scope_tests {
    use super::{CategoryRow, SettingsCategory, SettingsScope, SettingsView};

    fn labels(rows: &[CategoryRow]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                CategoryRow::Section(label) => format!("section:{label}"),
                CategoryRow::Tab(category) => category.id().to_string(),
            })
            .collect()
    }

    #[test]
    fn global_scope_uses_the_shared_web_groups_and_order() {
        let expected: Vec<String> = crate::session::config::settings_schema::SETTINGS_GROUPS
            .iter()
            .flat_map(|group| {
                std::iter::once(format!("section:{}", group.label)).chain(
                    group
                        .pages
                        .iter()
                        .filter(|page| page.tui)
                        .map(|page| page.id.to_string()),
                )
            })
            .collect();
        assert_eq!(
            labels(&SettingsView::categories_for_scope(SettingsScope::Global)),
            expected
        );
    }

    #[test]
    fn scoped_navigation_keeps_only_pages_with_editable_content() {
        let has_tab = |rows: &[CategoryRow], cat| rows.iter().any(|r| r.as_tab() == Some(cat));
        let repo = SettingsView::categories_for_scope(SettingsScope::Repo);
        let global = SettingsView::categories_for_scope(SettingsScope::Global);
        for cat in [SettingsCategory::TMUX, SettingsCategory::NOTIFICATIONS] {
            assert!(!has_tab(&repo, cat), "{cat:?} must be absent under Repo");
            assert!(
                has_tab(&global, cat),
                "{cat:?} must be present under Global"
            );
        }
        for cat in [SettingsCategory::SANDBOX, SettingsCategory::HOOKS] {
            assert!(has_tab(&repo, cat), "{cat:?} has repo-editable fields");
        }
        let profile = SettingsView::categories_for_scope(SettingsScope::Profile);
        assert!(has_tab(&profile, SettingsCategory::IDLE_AND_SLEEP));
        assert!(!has_tab(&profile, SettingsCategory::TUI_KEYS_AND_LIVE_SEND));
        assert!(!has_tab(&repo, SettingsCategory::TUI_KEYS_AND_LIVE_SEND));
    }

    #[test]
    #[serial_test::serial]
    fn repo_scope_rebuilds_fields_with_the_repo_policy() {
        let (_temp, _guard, mut view) = super::test_util::fresh_view();
        view.scope = SettingsScope::Repo;
        view.rebuild_categories_for_scope();
        view.selected_category = view
            .categories
            .iter()
            .position(|row| row.as_tab() == Some(SettingsCategory::DEFAULTS))
            .expect("Defaults is visible in Repo scope");
        view.rebuild_fields();
        let idents: Vec<String> = view.fields.iter().map(|field| field.ident()).collect();
        assert!(idents.contains(&"session.agent_detect_as".to_string()));
        assert!(!idents.contains(&"session.agent_command_override".to_string()));
    }
}

#[cfg(test)]
pub(super) mod test_util {
    use super::SettingsView;
    use crate::session::test_support::{isolate_app_dir_at, AppDirGuard};
    use crate::session::Storage;
    use tempfile::TempDir;

    /// A `SettingsView` over an isolated app dir. Keep both guards alive for
    /// the test body: `AppDirGuard` restores the env before the `TempDir`
    /// deletes itself.
    pub fn fresh_view() -> (TempDir, AppDirGuard, SettingsView) {
        let temp = TempDir::new().unwrap();
        let guard = isolate_app_dir_at(temp.path());
        let _ = Storage::new_unwatched("test").unwrap();
        let view = SettingsView::new("test", None).unwrap();
        (temp, guard, view)
    }
}

#[cfg(test)]
mod loaded_value_tests {
    use super::*;
    use crate::session::Storage;
    use serial_test::serial;
    use tempfile::TempDir;

    /// A breakpoint hand-written below the renderer's floor still loads and
    /// saves: the renderer raises it to 50, so the schema accepts it instead of
    /// blocking the save of every field on the tab.
    #[test]
    #[serial]
    fn a_narrow_breakpoint_below_the_floor_does_not_block_an_unrelated_save() {
        let temp = TempDir::new().unwrap();
        let home = crate::session::test_support::isolate_home(temp.path());
        let _ = Storage::new_unwatched("test").unwrap();
        update_config(|config| config.session.narrow_breakpoint = 40).unwrap();

        let mut view = SettingsView::new("test", None).unwrap();
        view.scope = SettingsScope::Global;
        view.rebuild_categories_for_scope();
        view.selected_category = view
            .categories
            .iter()
            .position(|row| row.as_tab() == Some(SettingsCategory::DEFAULTS))
            .expect("the Session tab is visible for the global scope");
        view.rebuild_fields();
        assert!(
            view.fields
                .iter()
                .any(|field| field.label == "Narrow layout below this width"),
            "the Session tab carries the breakpoint field"
        );

        // An unrelated edit on the same tab, as the reported flow had it.
        view.global_config.session.snooze_duration_minutes = 17;
        view.recompute_dirty();
        view.save().unwrap();

        assert_eq!(
            view.error_message, None,
            "a loaded 40 must not block the save"
        );
        let on_disk = Config::load().unwrap();
        assert_eq!(on_disk.session.snooze_duration_minutes, 17);
        assert_eq!(
            on_disk.session.narrow_breakpoint, 40,
            "the value the user wrote is kept as written"
        );
        drop(home);
    }
}

#[cfg(test)]
mod dirty_tracking_tests {
    use super::*;
    use crate::session::Storage;
    use serial_test::serial;
    use tempfile::TempDir;

    /// The `HomeGuard` comes first so it drops before the `TempDir`, and it
    /// holds the process-global env lock for the whole body.
    fn fresh_view() -> (
        crate::session::test_support::HomeGuard,
        TempDir,
        SettingsView,
    ) {
        let temp = TempDir::new().unwrap();
        let home = crate::session::test_support::isolate_home(temp.path());
        let _ = Storage::new_unwatched("test").unwrap();
        let view = SettingsView::new("test", None).unwrap();
        (home, temp, view)
    }

    /// A telemetry toggle the Daemon refused goes back to the saved value, with the error
    /// shown, and leaves other unsaved edits flagged.
    #[test]
    #[serial]
    fn an_unsaved_consent_change_restores_the_toggle() {
        let (_home, _temp, mut view) = fresh_view();
        view.global_config.telemetry.enabled = true;
        view.save().unwrap();
        assert_eq!(
            view.success_message.as_deref(),
            Some("Saving telemetry setting…"),
            "a consent change is not reported saved before the Daemon answers"
        );
        assert!(view.success_message_expires_at.is_none());
        // A view reopened before the Daemon answers read the old value.
        let mut reopened = SettingsView::new("test", None).unwrap();
        assert!(!reopened.global_config.telemetry.enabled);
        crate::session::update_config(|c| c.telemetry.enabled = true).unwrap();
        view.consent_saved();
        assert_eq!(view.success_message.as_deref(), Some("Settings saved"));
        assert!(view.global_config.telemetry.enabled);
        reopened.consent_saved();
        assert!(reopened.global_config.telemetry.enabled);
        assert!(!reopened.has_changes);

        crate::session::update_config(|c| c.telemetry.enabled = false).unwrap();

        view.consent_not_saved("Telemetry setting not saved: read-only".into());
        assert!(!view.global_config.telemetry.enabled);
        assert!(!view.has_changes);
        assert_eq!(view.success_message, None);
        assert_eq!(
            view.error_message.as_deref(),
            Some("Telemetry setting not saved: read-only")
        );

        view.global_config.default_profile = "other".into();
        view.consent_not_saved("again".into());
        assert!(view.has_changes, "an unrelated edit stays unsaved");
    }

    /// The unsaved-changes flag is diff-based, not a one-way latch, and a
    /// save resets the baseline it diffs against.
    #[test]
    #[serial]
    fn unsaved_changes_track_the_diff_from_the_last_save() {
        let (_home, _temp, mut view) = fresh_view();
        assert!(!view.has_changes, "a freshly loaded view is clean");

        let original = view.global_config.default_profile.clone();

        view.global_config.default_profile = format!("{original}-edited");
        view.recompute_dirty();
        assert!(view.has_changes, "an edit marks unsaved changes");

        view.global_config.default_profile = original;
        view.recompute_dirty();
        assert!(
            !view.has_changes,
            "reverting the edit should clear unsaved changes"
        );

        // Saving adopts the live config as the new baseline.
        view.scope = SettingsScope::Profile;

        view.profile_config.description = Some("from-save".to_string());
        view.recompute_dirty();
        assert!(view.has_changes, "the edit is pending before save");

        view.save().unwrap();
        assert!(!view.has_changes, "saving clears the flag");

        // Reverting to the pre-save value is now itself a change to save.
        view.profile_config.description = None;
        view.recompute_dirty();
        assert!(
            view.has_changes,
            "the post-save baseline tracks the saved value"
        );
    }

    /// Cycling to another profile adopts that profile as the baseline, so
    /// loading its overrides is not an unsaved change and a save does not
    /// diff against the previous profile.
    #[test]
    #[serial]
    fn cycling_profiles_rebases_the_dirty_and_save_baseline() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (_home, _temp, mut view) = fresh_view();
        let other: ProfileConfig = toml::from_str("description = \"other-desc\"\n").unwrap();
        crate::session::create_profile("other").unwrap();
        crate::session::save_profile_config("other", &other).unwrap();

        view.scope = SettingsScope::Profile;
        view.available_profiles = vec!["test".to_string(), "other".to_string()];
        view.handle_key(KeyEvent::new(KeyCode::Char('}'), KeyModifiers::NONE));
        assert_eq!(view.profile, "other");

        view.recompute_dirty();
        assert!(!view.has_changes, "a freshly cycled profile is clean");

        view.profile_config.description = Some("edited".to_string());
        view.recompute_dirty();
        assert!(view.has_changes);
        view.save().unwrap();
        assert_eq!(
            load_profile_config("other").unwrap().description.as_deref(),
            Some("edited")
        );

        view.profile_config.description = Some("other-desc".to_string());
        view.recompute_dirty();
        view.save().unwrap();
        view.profile_config.description = None;
        view.recompute_dirty();
        assert!(view.has_changes, "a clear is diffed against this profile");
        view.save().unwrap();
        assert_eq!(load_profile_config("other").unwrap().description, None);
    }

    /// A global field written by another process while the pane sits open
    /// must survive the save, rather than being reverted by the open-time
    /// snapshot.
    #[test]
    #[serial]
    fn global_save_preserves_concurrent_external_edit() {
        let (_home, _temp, mut view) = fresh_view();
        view.scope = SettingsScope::Global;

        view.global_config.default_profile = "edited-by-user".to_string();
        view.recompute_dirty();

        // A peer writes an unrelated global field after the baseline snapshot.
        crate::session::config::update_config(|c| {
            c.session.confirm_delete = false;
        })
        .unwrap();

        view.save().unwrap();

        let on_disk = Config::load().unwrap();
        assert_eq!(
            on_disk.default_profile, "edited-by-user",
            "the field the user edited must be applied"
        );
        assert!(
            !on_disk.session.confirm_delete,
            "a peer's concurrent edit to a field the user never touched must survive the save"
        );
    }

    #[test]
    #[serial]
    fn global_save_with_no_edits_preserves_concurrent_external_edit() {
        let (_home, _temp, mut view) = fresh_view();
        view.scope = SettingsScope::Global;

        crate::session::config::update_config(|c| {
            c.session.confirm_delete = false;
        })
        .unwrap();

        view.save().unwrap();

        assert!(
            !Config::load().unwrap().session.confirm_delete,
            "an edit-free save must not revert a peer's write"
        );
    }

    /// A resync re-applies the staged diff per user-editable field over the
    /// disk state, while a lifecycle-owned field takes the disk value.
    #[test]
    #[serial]
    fn resync_after_plugin_mutation_preserves_staged_edits() {
        let (_home, _temp, mut view) = fresh_view();
        view.scope = SettingsScope::Global;
        update_config(|c| {
            let a = c.plugins.entry("a".into()).or_default();
            a.source = Some("/fixture/a".into());
            a.grant = Some(crate::session::CapabilityGrant {
                manifest_hash: "sha256:abc".into(),
                capabilities: vec!["net".into()],
                env_policy: None,
                granted_at: crate::time::Timestamp::now(),
            });
        })
        .unwrap();
        view.global_config = Config::load().unwrap();
        view.snapshot_baseline();

        view.global_config
            .plugins
            .entry("a".to_string())
            .or_default()
            .enabled = false;
        view.recompute_dirty();
        assert!(view.has_changes);

        // A lifecycle operation dismisses an update for "a" and installs "b".
        crate::session::config::update_config(|c| {
            let a = c.plugins.entry("a".to_string()).or_default();
            a.dismissed_update = Some("fresh-fingerprint".into());
            c.plugins.entry("b".to_string()).or_default().enabled = true;
        })
        .unwrap();

        view.resync_after_plugin_mutation();

        let a = view.global_config.plugins.get("a").expect("a survives");
        assert!(!a.enabled, "the staged toggle must survive the resync");
        assert_eq!(a.dismissed_update.as_deref(), Some("fresh-fingerprint"));
        assert!(
            a.grant.is_some(),
            "the lifecycle-written grant must win over the staged copy"
        );
        assert!(
            view.global_config.plugins.contains_key("b"),
            "the disk-side install must appear in the staged view"
        );
        assert!(view.has_changes, "the staged toggle keeps the view dirty");
    }

    #[tokio::test]
    #[serial]
    async fn plugin_resync_invalidates_affected_editors_and_rebinds_unrelated_fields() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        for editor in ["text", "list", "unrelated"] {
            for mutation in ["replacement", "removal", "field-disappearance", "unchanged"] {
                let (_home, _temp, mut view) = fresh_view();
                let source = tempfile::tempdir().unwrap();
                let manifest = "id = \"acme.editor\"\nname = \"Editor\"\nversion = \"1.0.0\"\napi_version = 14\n[[settings]]\nkey = \"text\"\nlabel = \"Text\"\ntype = \"string\"\ndefault = \"old\"\n[[settings]]\nkey = \"items\"\nlabel = \"Items\"\ntype = \"string_list\"\ndefault = []\n";
                std::fs::write(source.path().join("aoe-plugin.toml"), manifest).unwrap();
                crate::plugin::install::install(source.path().to_str().unwrap(), true, false)
                    .await
                    .unwrap();
                view.scope = SettingsScope::Global;
                view.global_config = Config::load().unwrap();
                view.snapshot_baseline();
                view.plugin_manager = crate::tui::dialogs::PluginManagerDialog::embedded();
                let category = if editor == "unrelated" {
                    SettingsCategory::WORKTREES
                } else {
                    SettingsCategory::PLUGINS
                };
                view.selected_category = view
                    .categories
                    .iter()
                    .position(|row| row.as_tab() == Some(category))
                    .unwrap();
                view.focus = SettingsFocus::Fields;
                view.plugins_fields_focus = true;
                let identity = match editor {
                    "text" => "plugin:acme.editor.text",
                    "list" => "plugin:acme.editor.items",
                    _ => "worktree.path_template",
                };
                if editor != "unrelated" {
                    // The field list shows only the plugin under the manager's
                    // cursor, and registry row order is not ours to assume: the
                    // `aoe.web` builtin is compiled in only under `web`, and
                    // there it holds row 0. Select the fixture's row the way a
                    // settings search jump does.
                    assert!(view.plugin_manager.select_plugin_owning_ident(identity));
                }
                view.rebuild_fields();
                // Preserve an editor across a change in field order, not just a reload.
                if mutation == "unchanged" || editor == "unrelated" {
                    view.fields.rotate_left(1);
                }
                view.selected_field = view
                    .fields
                    .iter()
                    .position(|field| field.ident() == identity)
                    .unwrap();
                let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
                view.handle_key(key(KeyCode::Enter));
                if editor == "list" {
                    view.handle_key(key(KeyCode::Char('a')));
                }
                view.handle_key(key(KeyCode::Char('z')));
                match mutation {
                    "replacement" => {
                        crate::plugin::install::uninstall("acme.editor").unwrap();
                        crate::plugin::install::install(
                            source.path().to_str().unwrap(),
                            true,
                            false,
                        )
                        .await
                        .unwrap();
                    }
                    "removal" => crate::plugin::install::uninstall("acme.editor").unwrap(),
                    "field-disappearance" => {
                        std::fs::write(crate::plugin::plugins_dir().unwrap().join("acme.editor/aoe-plugin.toml"),
                            "id = \"acme.editor\"\nname = \"Editor\"\nversion = \"1.0.0\"\napi_version = 14\n").unwrap();
                        crate::plugin::reload_registry();
                    }
                    _ => {
                        update_config(|config| {
                            config
                                .plugins
                                .get_mut("acme.editor")
                                .unwrap()
                                .dismissed_update = Some("new notice".into())
                        })
                        .unwrap();
                    }
                }
                view.resync_after_plugin_mutation();
                let retained = editor == "unrelated" || mutation == "unchanged";
                assert_eq!(
                    view.editing_input.is_some() || view.list_edit_state.is_some(),
                    retained,
                    "{editor}/{mutation}"
                );
                if retained {
                    assert_eq!(view.fields[view.selected_field].ident(), identity);
                    view.handle_key(key(KeyCode::Enter));
                    if editor == "unrelated" {
                        assert!(view.global_config.worktree.path_template.ends_with('z'));
                    } else if editor == "text" {
                        assert_eq!(
                            view.global_config.plugins["acme.editor"].settings["text"].as_str(),
                            Some("oldz")
                        );
                    } else {
                        assert_eq!(
                            view.global_config.plugins["acme.editor"].settings["items"]
                                .as_array()
                                .unwrap()[0]
                                .as_str(),
                            Some("z")
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn settings_save_and_resync_discard_removed_or_replaced_plugins() {
        for resync in [false, true] {
            for reinstall in [false, true] {
                let (_home, _temp, mut view) = fresh_view();
                let _reload = crate::plugin::ReloadRegistryOnDrop;
                let source = tempfile::tempdir().unwrap();
                std::fs::write(source.path().join("aoe-plugin.toml"),
                    "id = \"acme.settings-race\"\nname = \"Settings race\"\nversion = \"1.0.0\"\napi_version = 2\n").unwrap();
                let input = source.path().to_str().unwrap();
                crate::plugin::install::install(input, true, false)
                    .await
                    .unwrap();
                view.scope = SettingsScope::Global;
                view.global_config = Config::load().unwrap();
                view.snapshot_baseline();
                let original = view.global_config.plugins["acme.settings-race"].clone();
                let staged = view
                    .global_config
                    .plugins
                    .get_mut("acme.settings-race")
                    .unwrap();
                staged.enabled = false;
                staged
                    .settings
                    .insert("stale".into(), toml::Value::Boolean(true));
                view.global_config.default_profile = "unrelated-staged-edit".into();
                view.recompute_dirty();
                crate::plugin::install::uninstall("acme.settings-race").unwrap();
                assert!(!Config::load()
                    .unwrap()
                    .plugins
                    .contains_key("acme.settings-race"));
                if reinstall {
                    crate::plugin::install::install(input, true, false)
                        .await
                        .unwrap();
                    assert_ne!(
                        serde_json::to_value(original.grant).unwrap(),
                        serde_json::to_value(
                            &Config::load().unwrap().plugins["acme.settings-race"].grant
                        )
                        .unwrap()
                    );
                }
                let fresh = Config::load().unwrap().plugins;
                if resync {
                    view.resync_after_plugin_mutation();
                    assert_eq!(
                        serde_json::to_value(&view.global_config.plugins).unwrap(),
                        serde_json::to_value(&fresh).unwrap()
                    );
                    assert!(view.has_changes, "unrelated edit stays staged");
                }
                view.save().unwrap();
                let persisted = Config::load().unwrap();
                assert_eq!(persisted.default_profile, "unrelated-staged-edit");
                assert_eq!(
                    serde_json::to_value(&persisted.plugins).unwrap(),
                    serde_json::to_value(&fresh).unwrap()
                );
                assert_eq!(
                    serde_json::to_value(&view.global_config.plugins).unwrap(),
                    serde_json::to_value(&fresh).unwrap()
                );
                assert!(!view.has_changes);
                assert_eq!(
                    crate::plugin::plugins_dir()
                        .unwrap()
                        .join("acme.settings-race")
                        .exists(),
                    reinstall
                );
                assert_eq!(
                    crate::plugin::lockfile::Lockfile::load()
                        .unwrap()
                        .get("acme.settings-race")
                        .is_some(),
                    reinstall
                );
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn settings_busy_refusal_preserves_staging_and_builtin_first_toggle() {
        let (_home, _temp, mut view) = fresh_view();
        view.scope = SettingsScope::Global;
        // A pending plugin edit must not be silently lost on busy refusal,
        // even when fresh lifecycle identity will later discard that edit.
        view.global_config
            .plugins
            .entry("acme.staged".into())
            .or_default()
            .enabled = false;
        view.global_config.default_profile = "pending".into();
        view.recompute_dirty();
        let lease = crate::plugin::install::begin_operation().unwrap();
        assert!(view
            .save()
            .unwrap_err()
            .to_string()
            .contains("another plugin operation"));
        assert!(!view.global_config.plugins["acme.staged"].enabled);
        assert!(view.has_changes);
        drop(lease);
        for builtin in crate::plugin::registry::BUILTINS {
            let manifest =
                aoe_plugin_api::PluginManifest::from_toml_str(builtin.manifest_toml).unwrap();
            let id = manifest.id.as_str().to_owned();
            view.global_config.plugins.clear();
            view.snapshot_baseline();
            view.global_config
                .plugins
                .entry(id.clone())
                .or_default()
                .enabled = false;
            view.save().unwrap();
            assert!(!Config::load().unwrap().plugins[&id].enabled);
        }
    }

    /// The Plugins tab is Global-only, so `]` from either sub-pane switches
    /// scope and falls back to the new scope's first tab.
    #[test]
    #[serial]
    fn scope_keys_from_plugins_tab_switch_scope_in_both_sub_panes() {
        use crossterm::event::{KeyCode, KeyEvent};

        for fields_subfocus in [false, true] {
            let (_home, _temp, mut view) = fresh_view();
            view.scope = SettingsScope::Global;
            let plugins_idx = view
                .categories
                .iter()
                .position(|r| *r == CategoryRow::Tab(SettingsCategory::PLUGINS))
                .expect("Plugins tab exists in Global scope");
            view.selected_category = plugins_idx;
            view.rebuild_fields();
            view.focus = SettingsFocus::Fields;
            view.plugins_fields_focus = fields_subfocus;

            view.handle_key(KeyEvent::from(KeyCode::Char(']')));

            assert_eq!(
                view.scope,
                SettingsScope::Profile,
                "']' must switch scope with fields_subfocus={fields_subfocus}"
            );
            assert_ne!(
                view.current_category(),
                SettingsCategory::PLUGINS,
                "the Global-only Plugins tab falls back to another tab in Profile scope"
            );
        }
    }
}

#[cfg(test)]
mod search_tests {
    use super::fuzzy_settings_score;

    const TITLE: &str = "Session Max Concurrent Workers";
    const FULL: &str = "Session Max Concurrent Workers How many agents run at once";

    #[test]
    fn every_token_must_match_and_a_title_hit_outranks_a_description_hit() {
        // An empty query scores 0, so the popup lists every field.
        for query in ["", "   "] {
            assert_eq!(fuzzy_settings_score(query, TITLE, FULL), Some(0));
        }

        // Fuzzy matching covers acronyms, and multi-token queries keep AND
        // semantics in any order.
        for query in ["mcw", "max workers", "workers max"] {
            assert!(
                fuzzy_settings_score(query, TITLE, FULL).is_some(),
                "{query}"
            );
        }
        assert!(
            fuzzy_settings_score("max banana", TITLE, FULL).is_none(),
            "a token with no match drops the field"
        );
        assert!(fuzzy_settings_score(
            "mcw",
            "Appearance Theme",
            "Appearance Theme Dashboard looks"
        )
        .is_none());

        // So "sandbox" surfaces the Sandbox tab's own settings ahead of the
        // fields that only mention it in prose.
        let title_hit = fuzzy_settings_score(
            "sandbox",
            "Sandbox Default Image",
            "Sandbox Default Image Container image to use",
        )
        .expect("title should match");
        let desc_hit = fuzzy_settings_score(
            "sandbox",
            "Session Host Environment",
            "Session Host Environment For secrets use the sandbox environment instead",
        )
        .expect("description should match");
        assert!(
            title_hit > desc_hit,
            "title match ({title_hit}) must outrank description match ({desc_hit})"
        );
    }
}

#[cfg(test)]
mod scroll_tests {
    use super::test_util::fresh_view;
    use ratatui::layout::Rect;
    use serial_test::serial;

    /// Overflow the fields panel so the scroll math has room to move.
    fn make_overflowing(view: &mut super::SettingsView) {
        assert!(
            view.fields.len() > 1,
            "the default category should load several fields"
        );
        view.fields_content_width = 60;
        view.fields_viewport_height = 3;
        view.fields_scroll_offset = 0;
        assert!(
            view.max_fields_scroll() > 0,
            "test setup must produce an overflowing panel"
        );
    }

    /// A wheel advances the fields offset either way, clamped to the panel.
    #[test]
    #[serial]
    fn wheel_scrolls_fields_panel_with_clamping() {
        let (_t, _guard, mut view) = fresh_view();
        make_overflowing(&mut view);
        let max = view.max_fields_scroll();

        assert!(view.handle_wheel_scroll(false), "wheel-down must move");
        assert_eq!(
            view.fields_scroll_offset,
            1.min(max),
            "one wheel notch scrolls one line"
        );

        for _ in 0..50 {
            view.handle_wheel_scroll(false);
        }
        assert_eq!(view.fields_scroll_offset, max, "must clamp at the bottom");
        assert!(
            !view.handle_wheel_scroll(false),
            "a wheel at the bottom is a no-op"
        );

        for _ in 0..50 {
            view.handle_wheel_scroll(true);
        }
        assert_eq!(view.fields_scroll_offset, 0, "must clamp at the top");
        assert!(
            !view.handle_wheel_scroll(true),
            "a wheel at the top is a no-op"
        );
    }

    /// The hit test covers the bar plus the padding column to its left, and
    /// a drag maps the track row onto the scroll range.
    #[test]
    #[serial]
    fn scrollbar_hit_test_and_drag() {
        let (_t, _guard, mut view) = fresh_view();
        view.scrollbar_area = Rect::new(70, 3, 1, 10);

        assert!(view.hit_scrollbar(70, 5), "on the bar");
        assert!(view.hit_scrollbar(69, 5), "padding column left of the bar");
        assert!(!view.hit_scrollbar(68, 5), "two columns left is a miss");
        assert!(!view.hit_scrollbar(71, 5), "right of the bar is a miss");
        assert!(!view.hit_scrollbar(70, 2), "above the track is a miss");
        assert!(!view.hit_scrollbar(70, 13), "below the track is a miss");

        view.scrollbar_area = Rect::default();
        assert!(!view.hit_scrollbar(70, 5), "no bar => no hit");

        // Dragging the thumb pins the offset to either end of the track.
        make_overflowing(&mut view);
        let max = view.max_fields_scroll();
        view.scrollbar_area = Rect::new(70, 3, 1, 10); // rows 3..=12

        assert!(view.scrollbar_drag_to_row(12), "drag to the bottom moves");
        assert_eq!(view.fields_scroll_offset, max, "bottom of track => max");

        assert!(view.scrollbar_drag_to_row(3), "drag to the top moves");
        assert_eq!(view.fields_scroll_offset, 0, "top of track => 0");

        view.scrollbar_drag_to_row(99);
        assert_eq!(view.fields_scroll_offset, max, "past-bottom clamps to max");
    }

    /// While the popup is open the wheel drives the hit cursor, not the
    /// fields behind it.
    #[test]
    #[serial]
    fn wheel_moves_search_selection_when_popup_open() {
        let (_t, _guard, mut view) = fresh_view();
        view.open_search(); // empty query lists every interactive field
        assert!(
            view.search_hits.len() > 1,
            "an empty query should list many hits"
        );
        let baseline_offset = view.fields_scroll_offset;

        assert!(view.handle_wheel_scroll(false), "wheel-down moves a hit");
        assert_eq!(view.search_selected, 1);
        assert_eq!(
            view.fields_scroll_offset, baseline_offset,
            "the background fields must not scroll while the popup owns the wheel"
        );

        assert!(view.handle_wheel_scroll(true), "wheel-up moves a hit");
        assert_eq!(view.search_selected, 0);
        assert!(
            !view.handle_wheel_scroll(true),
            "at the first hit a wheel-up is a no-op"
        );
    }
}
