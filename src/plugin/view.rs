//! The shared plugin view-model: one Rust description of a plugin that both the

use aoe_plugin_api::UiSlot;
use serde::Serialize;

use super::registry::LoadedPlugin;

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
    /// `"header"` or `"sidebar"`: where the desktop dashboard lists the page.
    pub placement: &'static str,
    /// The page opted in to showing the session it opens in a pane below itself.
    pub split_view: bool,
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
        }
    }

    fn capability_ids(&self) -> Vec<String> {
        self.manifest
            .capabilities
            .iter()
            .map(|c| c.as_str().to_string())
            .collect()
    }

    pub fn pages(&self) -> impl Iterator<Item = PluginPageView> + '_ {
        self.manifest
            .ui
            .iter()
            .filter(|u| u.slot == UiSlot::Page)
            .map(|u| PluginPageView {
                plugin_id: self.id().to_string(),
                id: u.id.clone(),
                title: u.title.clone().unwrap_or_default(),
                icon: u.icon.clone(),
                url: page_url(self.id(), &u.id),
                capabilities: self.capability_ids(),
                deep_link: u.deep_link,
                placement: u.placement.unwrap_or_default().as_str(),
                split_view: u.split_view,
            })
    }
}
