//! The shared plugin view-model: one Rust description of a plugin that both the

use aoe_plugin_api::{UiContribution, UiSlot};
use serde::Serialize;

use super::lockfile::Lockfile;
use super::registry::{LoadedPlugin, PluginRegistry};
use super::ui_state::{TerminalPage, TerminalPageState};
use crate::session::Config;

#[derive(Debug, Clone, Serialize)]
pub struct PluginView {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub icon: Option<String>,
    pub icon_asset_url: Option<String>,
    pub enabled: bool,
    pub builtin: bool,
    pub validation: String,
    pub source: Option<String>,
    pub capabilities: Vec<String>,
    pub ui_contributions: Vec<UiContributionView>,
    pub granted: bool,
    pub needs_reapproval: bool,
    /// The installed files, which may change without changing the version.
    pub revision: Option<String>,
    /// The installed publication an update check must describe.
    pub installation_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UiContributionView {
    pub slot: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Where a `page` slot's bundle is served.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A declared page of an active plugin, as listed by `GET /api/plugins/ui-state`.
#[derive(Debug, Clone, Serialize)]
pub struct PluginPageView {
    pub plugin_id: String,
    pub id: String,
    pub title: String,
    pub icon: Option<String>,
    pub url: String,
    /// The page's bridge gates on these; the grant covers all of them for an active plugin.
    pub capabilities: Vec<String>,
    /// The page opted in to receive the `?link=` value of its dashboard URL.
    pub deep_link: bool,
    /// The page's plugin answers the command palette's search.
    pub search: bool,
    /// The worker that answers it now, which another start names differently. Set by the Daemon's
    /// response; missing while none can.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_worker: Option<String>,
    /// `"header"` or `"sidebar"`: where the desktop dashboard lists the page.
    pub placement: &'static str,
    /// The page opted in to showing the session it opens in a split pane.
    pub split_view: bool,
    /// The page may load `https:` images.
    pub web_images: bool,
    /// The page's `visible_when` setting is off: the dashboard leaves the page out of its lists, and a direct link still opens it.
    pub hidden: bool,
    /// Lets the dashboard tell an open page that another version of its file is installed.
    pub revision: Option<String>,
}

pub fn page_url(plugin_id: &str, page_id: &str) -> String {
    format!("/api/plugins/{plugin_id}/pages/{page_id}")
}

impl LoadedPlugin {
    pub fn view(&self) -> PluginView {
        PluginView {
            id: self.id().to_string(),
            name: self.manifest.name.clone(),
            version: self.manifest.version.clone(),
            description: self.manifest.description.clone(),
            icon: self.manifest.icon.clone(),
            icon_asset_url: (self.manifest.icon_asset.is_some() && self.dir.is_some())
                .then(|| format!("/plugin-icons/{}", self.id())),
            enabled: self.enabled,
            builtin: self.builtin(),
            validation: self.validation.as_str().to_string(),
            source: self.source.clone(),
            capabilities: self.capability_ids(),
            ui_contributions: self
                .manifest
                .ui
                .iter()
                .map(|u| UiContributionView {
                    slot: u.slot.as_str().to_string(),
                    id: u.id.clone(),
                    title: u.title.clone(),
                    icon: u.icon.clone(),
                    url: (u.slot == UiSlot::Page).then(|| page_url(self.id(), &u.id)),
                })
                .collect(),
            granted: self.granted,
            needs_reapproval: self.needs_reapproval(),
            revision: None,
            installation_id: None,
        }
    }

    /// [`Self::view`] with what `lock` records. A row the lock entry does not describe takes no
    /// identity, so no update check attaches to it.
    pub fn locked_view(&self, lock: &Lockfile) -> PluginView {
        let mut view = self.view();
        if let Some(locked) = lock.get(self.id()) {
            view.revision = Some(locked.revision().to_string());
            view.installation_id = locked
                .describes(&self.manifest_hash, self.granted)
                .then(|| locked.identity());
        }
        view
    }

    fn capability_ids(&self) -> Vec<String> {
        self.manifest
            .capabilities
            .iter()
            .map(|c| c.as_str().to_string())
            .collect()
    }

    pub fn has_conditional_page(&self) -> bool {
        self.manifest.ui.iter().any(|u| u.visible_when.is_some())
    }

    /// A `bool` setting's value in the global config, the only layer plugin settings share across
    /// profiles and projects; unset falls back to the declared default, then to off.
    pub(super) fn bool_setting(&self, config: &Config, key: &str) -> bool {
        config
            .plugins
            .get(self.id())
            .and_then(|plugin| plugin.settings.get(key)?.as_bool())
            .or_else(|| {
                let setting = self.manifest.settings.iter().find(|s| s.key == key)?;
                setting.default.as_ref()?.as_bool()
            })
            .unwrap_or(false)
    }

    pub fn pages<'a>(
        &'a self,
        config: &'a Config,
        registry: &'a PluginRegistry,
    ) -> impl Iterator<Item = PluginPageView> + 'a {
        self.manifest
            .ui
            .iter()
            .filter(|u| u.slot == UiSlot::Page)
            .map(move |u| PluginPageView {
                plugin_id: self.id().to_string(),
                id: u.id.clone(),
                title: u.title.clone().unwrap_or_default(),
                icon: u.icon.clone(),
                url: page_url(self.id(), &u.id),
                capabilities: self.capability_ids(),
                deep_link: u.deep_link,
                search: u.search.is_some(),
                search_worker: None,
                placement: u.placement.unwrap_or_default().as_str(),
                split_view: u.split_view,
                // The page is served with them only while its file matches the revision.
                web_images: self.loads_web_images(&u.id)
                    && registry
                        .page_revision(&page_url(self.id(), &u.id))
                        .is_some(),
                hidden: self.hides(u, config),
                revision: registry
                    .page_revision(&page_url(self.id(), &u.id))
                    .map(str::to_string),
            })
    }

    /// The `bool` setting that shows the page `page_id`, if it depends on one.
    pub(super) fn page_setting(&self, page_id: &str) -> Option<&str> {
        let mut pages = self.manifest.ui.iter().filter(|u| u.slot == UiSlot::Page);
        pages.find(|u| u.id == page_id)?.visible_when.as_deref()
    }

    fn hides(&self, ui: &UiContribution, config: &Config) -> bool {
        ui.visible_when
            .as_deref()
            .is_some_and(|key| !self.bool_setting(config, key))
    }

    /// The pages with a terminal view that the TUI lists: an unapproved plugin's too, so its row
    /// can say why it doesn't open.
    pub fn terminal_pages<'a>(
        &'a self,
        config: &'a Config,
    ) -> impl Iterator<Item = TerminalPage> + 'a {
        let state = if self.active() {
            Some(TerminalPageState::Ready)
        } else {
            (self.enabled && self.needs_reapproval()).then_some(TerminalPageState::NeedsApproval)
        };
        state.into_iter().flat_map(move |state| {
            self.manifest
                .ui
                .iter()
                .filter(move |u| {
                    u.slot == UiSlot::Page && !u.terminal.is_empty() && !self.hides(u, config)
                })
                .map(move |u| TerminalPage {
                    plugin_id: self.id().to_string(),
                    id: u.id.clone(),
                    title: u.title.clone().unwrap_or_default(),
                    state,
                    tmux_session: None,
                })
        })
    }
}
