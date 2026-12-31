//! Shared Settings navigation and field placement for the TUI and web dashboard.

use serde::Serialize;

use super::FieldDescriptor;

fn is_empty(values: &&[&str]) -> bool {
    values.is_empty()
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct SettingsGroup {
    pub label: &'static str,
    pub pages: &'static [SettingsPage],
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPage {
    pub id: &'static str,
    pub label: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blurb: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intro: Option<&'static str>,
    #[serde(skip_serializing_if = "is_empty")]
    pub keywords: &'static [&'static str],
    #[serde(skip_serializing_if = "is_empty")]
    pub replaces: &'static [&'static str],
    #[serde(skip_serializing_if = "is_false")]
    pub unavailable: bool,
    #[serde(skip_serializing_if = "is_empty")]
    pub linux_only_sections: &'static [&'static str],
    /// Sections whose fields this page renders on both surfaces.
    #[serde(skip_serializing_if = "is_empty")]
    pub sections: &'static [&'static str],
    /// TUI-only fields in the corresponding web page, whose web controls are bespoke.
    #[serde(skip)]
    pub tui_sections: &'static [&'static str],
    /// Whether the terminal app includes the page.
    #[serde(skip)]
    pub tui: bool,
    /// Browser-managed controls to identify without presenting fake TUI controls.
    #[serde(skip)]
    pub web_notice: Option<&'static str>,
}

const fn page(id: &'static str, label: &'static str) -> SettingsPage {
    SettingsPage {
        id,
        label,
        blurb: None,
        intro: None,
        keywords: &[],
        replaces: &[],
        unavailable: false,
        linux_only_sections: &[],
        sections: &[],
        tui_sections: &[],
        tui: true,
        web_notice: None,
    }
}

pub const TRASH_FIELDS: &[&str] = &[
    "delete_to_trash",
    "confirm_delete",
    "trash_retention_minutes",
];
pub const SLEEP_FIELDS: &[&str] = &[
    "prevent_sleep_when_active",
    "prevent_sleep_idle_grace_minutes",
];

pub static SETTINGS_GROUPS: &[SettingsGroup] = &[
    SettingsGroup {
        label: "Appearance",
        pages: &[
            SettingsPage {
                blurb: Some("Colors for the Web dashboard and the terminal app."),
                intro: Some("How the Web dashboard and the terminal app look."),
                keywords: &["dark mode", "light mode", "colour", "appearance"],
                sections: &["theme"],
                web_notice: Some("Dashboard fonts must be set in the Web dashboard."),
                ..page("theme", "Theme")
            },
            SettingsPage {
                blurb: Some("Which side panels show next to a Session, and how changes are shown."),
                intro: Some(
                    "Which panels open beside a Session, and how the sidebar and changes look.",
                ),
                keywords: &["side panel", "panels", "diff", "changes"],
                replaces: &["panels", "diff"],
                tui_sections: &["diff"],
                web_notice: Some(
                    "Per-browser panel and diff display settings must be set in the Web dashboard.",
                ),
                ..page("layout", "Layout")
            },
        ],
    },
    SettingsGroup {
        label: "Notifications",
        pages: &[SettingsPage {
            blurb: Some("Which Session events alert you, and the sounds they play."),
            intro: Some("What alerts you when a Session needs you, and the sounds it plays."),
            keywords: &["mute", "silence", "push", "alerts", "sound", "audio"],
            replaces: &["sound"],
            sections: &["sound", "web"],
            web_notice: Some(
                "Browser notification permissions must be set in the Web dashboard.",
            ),
            ..page("notifications", "Notifications")
        }],
    },
    SettingsGroup {
        label: "Access",
        pages: &[
            SettingsPage {
                blurb: Some("Browsers and phones signed in to the Web dashboard."),
                intro: Some(
                    "Browsers and phones signed in to this dashboard, and the passkeys they use.",
                ),
                keywords: &["phone", "browser", "sign out", "passkey"],
                tui: false,
                ..page("devices", "Devices & passkeys")
            },
            SettingsPage {
                blurb: Some("How you sign in to the Web dashboard, and what it lets you do."),
                intro: Some("How you sign in to this dashboard, and from where."),
                keywords: &["remote", "tunnel", "password", "passphrase", "token", "auth"],
                tui_sections: &["auth"],
                web_notice: Some(
                    "Remote Access and dashboard sign-in must be configured in the Web dashboard.",
                ),
                ..page("security", "Security")
            },
            SettingsPage {
                tui: false,
                unavailable: true,
                ..page("agent-access", "Agent access")
            },
        ],
    },
    SettingsGroup {
        label: "Agents & tools",
        pages: &[
            SettingsPage {
                tui: false,
                unavailable: true,
                ..page("agents", "Agents")
            },
            SettingsPage {
                blurb: Some("Extra tools your Agents can use."),
                intro: Some("Extra tools your Agents can use, from MCP servers."),
                keywords: &["tools", "mcp"],
                replaces: &["mcp"],
                sections: &["mcp"],
                web_notice: Some(
                    "Add, edit, remove and turn MCP servers on or off with `aoe mcp`, or in the Web dashboard.",
                ),
                ..page("mcp-servers", "MCP servers")
            },
            SettingsPage {
                blurb: Some("Reusable instructions shared with your Agents."),
                intro: Some(
                    "Reusable instructions your Agents share, and where each one comes from.",
                ),
                sections: &["skills"],
                web_notice: Some(
                    "Add, edit, adopt and sync skills with `aoe skill`, or in the Web dashboard.",
                ),
                ..page("skills", "Skills")
            },
            SettingsPage {
                blurb: Some("Add features to AoE."),
                intro: Some(
                    "Plugins add features to AoE. Featured ones have releases pinned in AoE. A pin doesn't mean that someone reviewed the code.",
                ),
                keywords: &["extensions", "marketplace"],
                ..page("plugins", "Plugins")
            },
            SettingsPage {
                blurb: Some("Who turns your speech into text."),
                intro: Some("Who turns your speech into text when you dictate."),
                keywords: &["microphone", "voice", "dictation", "transcribe", "whisper"],
                tui: false,
                ..page("speech", "Speech")
            },
            SettingsPage {
                blurb: Some("Realtime voice sessions. Calls are not available yet."),
                intro: Some("Turn on realtime voice sessions. Calls are not available yet."),
                keywords: &["voice", "realtime", "talk", "microphone"],
                sections: &["voice"],
                ..page("voice", "Voice")
            },
            SettingsPage {
                blurb: Some("Sessions your suggestion plugins propose."),
                intro: Some("Sessions your suggestion plugins propose, and how they start."),
                tui: false,
                ..page("suggestions", "Suggestions")
            },
        ],
    },
    SettingsGroup {
        label: "New Sessions",
        pages: &[
            SettingsPage {
                blurb: Some("How new Sessions start and behave, Structured view included."),
                intro: Some(
                    "How new Sessions start, and the model, mode and thinking level each Agent starts with.",
                ),
                keywords: &["session", "structured view", "acp"],
                replaces: &["session", "structured-view"],
                sections: &["session", "acp"],
                ..page("defaults", "Defaults")
            },
            SettingsPage {
                blurb: Some("Give each Session its own copy of the branch."),
                intro: Some(
                    "Give each Session its own copy of the branch, so two Agents never overwrite each other's files.",
                ),
                keywords: &["git", "branch", "worktree"],
                replaces: &["worktree"],
                sections: &["worktree"],
                ..page("worktrees", "Worktrees")
            },
            SettingsPage {
                blurb: Some("Run Agents inside a container, away from your files."),
                intro: Some(
                    "Run each Agent in its own container, so it can change only your Project's files and any Extra folders you add, not the rest of your computer. Settings with a lock ask for your passphrase.",
                ),
                keywords: &["container", "docker", "podman", "isolation"],
                sections: &["sandbox"],
                ..page("sandbox", "Sandbox")
            },
        ],
    },
    SettingsGroup {
        label: "Sessions",
        pages: &[
            SettingsPage {
                blurb: Some("Separate sets of Sessions, Projects and settings."),
                intro: Some("Separate sets of Sessions, Projects and settings."),
                web_notice: Some(
                    "Create or delete a Profile in the Profiles picker (P), rename one with `aoe profile rename`, or use the Web dashboard. Its description can be edited here.",
                ),
                ..page("profiles", "Profiles")
            },
            SettingsPage {
                unavailable: true,
                tui_sections: &["status_hooks"],
                ..page("hooks", "Hooks")
            },
            SettingsPage {
                blurb: Some("When idle Sessions stop, what happens to unused ones, keeping the computer awake, and keeping Sessions running on Linux."),
                intro: Some(
                    "When Idle Sessions stop, what happens to unused ones, and whether the computer stays awake while they work.",
                ),
                keywords: &["idle", "sleep", "awake", "auto-stop", "unused", "archive"],
                replaces: &["systemd"],
                linux_only_sections: &["systemd"],
                sections: &["systemd"],
                ..page("idle-and-sleep", "Idle & sleep")
            },
            SettingsPage {
                blurb: Some("Whether deleted Sessions go to the trash, and for how long."),
                intro: Some("Whether deleted Sessions go to the trash first, and for how long."),
                keywords: &["delete", "restore"],
                ..page("trash", "Trash")
            },
        ],
    },
    SettingsGroup {
        label: "Terminal",
        pages: &[
            SettingsPage {
                blurb: Some("How the terminal in the Web dashboard looks and types."),
                intro: Some("How the terminal in this dashboard looks and types."),
                keywords: &["font", "terminal"],
                replaces: &["terminal"],
                web_notice: Some(
                    "Web terminal display and typing preferences must be set in the Web dashboard.",
                ),
                ..page("web-terminal", "Web terminal")
            },
            SettingsPage {
                unavailable: true,
                ..page("tui-keys-and-live-send", "TUI keys & live-send")
            },
            SettingsPage {
                blurb: Some("How tmux behaves when you attach to a Session in a terminal."),
                intro: Some("How tmux behaves when you attach to a Session in a terminal."),
                sections: &["tmux"],
                ..page("tmux", "Tmux")
            },
        ],
    },
    SettingsGroup {
        label: "System",
        pages: &[
            SettingsPage {
                blurb: Some("When AoE checks for and installs updates."),
                intro: Some(
                    "When AoE checks for and installs updates, and how the Daemon is reached.",
                ),
                keywords: &["version", "upgrade"],
                sections: &["updates", "serve"],
                ..page("updates", "Updates")
            },
            SettingsPage {
                blurb: Some("Share anonymous usage data, or don't."),
                intro: Some("Whether AoE shares anonymous usage data."),
                keywords: &["telemetry", "analytics", "privacy"],
                replaces: &["telemetry"],
                tui_sections: &["telemetry"],
                ..page("usage-data", "Usage data")
            },
            SettingsPage {
                blurb: Some("How much AoE writes to its log files, and recent log output."),
                intro: Some("How much AoE writes to its log files, and what it wrote recently."),
                keywords: &["log level", "debug", "logging"],
                replaces: &["logging"],
                sections: &["logging"],
                web_notice: Some("Recent Daemon log output is available in the Web dashboard."),
                ..page("logs", "Logs")
            },
            SettingsPage {
                blurb: Some("Export your setup as one file that CityHall sets up each workspace from."),
                intro: Some(
                    "Export your setup as one file that CityHall sets up each workspace from.",
                ),
                tui: false,
                ..page("cityhall", "CityHall")
            },
        ],
    },
];

pub fn settings_page(id: &str) -> Option<&'static SettingsPage> {
    SETTINGS_GROUPS
        .iter()
        .flat_map(|group| group.pages)
        .find(|page| page.id == id)
}

/// Resolve a current page id or the id it replaced.
pub fn resolve_page_id(id: &str) -> Option<&'static str> {
    if let Some(page) = settings_page(id) {
        return Some(page.id);
    }
    SETTINGS_GROUPS
        .iter()
        .flat_map(|group| group.pages)
        .find(|page| page.replaces.contains(&id))
        .map(|page| page.id)
}

/// The web page that renders a descriptor. TUI-only sections intentionally have no web page.
pub fn page_for_descriptor(descriptor: &FieldDescriptor) -> Option<&'static str> {
    if let Some(page) = descriptor.web_tab.as_deref().and_then(resolve_page_id) {
        return Some(page);
    }
    if descriptor.section == "session" && TRASH_FIELDS.contains(&descriptor.field.as_str()) {
        return Some("trash");
    }
    if descriptor.section.starts_with("plugin:") {
        return Some("plugins");
    }
    SETTINGS_GROUPS
        .iter()
        .flat_map(|group| group.pages)
        .find(|page| page.sections.contains(&descriptor.section.as_str()))
        .map(|page| page.id)
}

/// The shared page id used by the TUI, including bespoke web pages' TUI-only fields.
pub fn tui_page_for_descriptor(descriptor: &FieldDescriptor) -> Option<&'static str> {
    page_for_descriptor(descriptor).or_else(|| {
        SETTINGS_GROUPS
            .iter()
            .flat_map(|group| group.pages)
            .find(|page| page.tui && page.tui_sections.contains(&descriptor.section.as_str()))
            .map(|page| page.id)
    })
}

pub fn typescript_declarations() -> String {
    let groups = serde_json::to_string_pretty(SETTINGS_GROUPS).expect("Settings groups serialize");
    let sleep = serde_json::to_string_pretty(SLEEP_FIELDS).expect("Sleep fields serialize");
    let trash = serde_json::to_string_pretty(TRASH_FIELDS).expect("Trash fields serialize");
    format!(
        "// Generated by `cargo xtask gen-settings-layout`. Do not edit.\n\nexport const SETTINGS_GROUPS = {groups} as const;\n\nexport const SLEEP_FIELDS = {sleep} as const;\n\nexport const TRASH_FIELDS = {trash} as const;\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::config::settings_schema::descriptor;
    use std::collections::HashSet;

    #[test]
    fn page_ids_and_groups_are_unique_and_nonempty() {
        let mut ids = HashSet::new();
        for group in SETTINGS_GROUPS {
            assert!(!group.pages.is_empty(), "{}", group.label);
            for page in group.pages {
                assert!(ids.insert(page.id), "duplicate page {}", page.id);
                assert!(settings_page(page.id).is_some());
                for old in page.replaces {
                    assert_eq!(resolve_page_id(old), Some(page.id));
                }
            }
        }
    }

    #[test]
    fn every_shown_page_has_an_intro() {
        for page in SETTINGS_GROUPS.iter().flat_map(|group| group.pages) {
            assert!(page.unavailable || page.intro.is_some(), "{}", page.id);
        }
    }

    #[test]
    fn page_for_descriptor_handles_web_tab_and_trash() {
        let overridden = descriptor("theme", "idle_decay_minutes").unwrap();
        assert_eq!(page_for_descriptor(overridden), Some("layout"));
        let trash = descriptor("session", "delete_to_trash").unwrap();
        assert_eq!(page_for_descriptor(trash), Some("trash"));
        let plain = descriptor("theme", "name").unwrap();
        assert_eq!(page_for_descriptor(plain), Some("theme"));
        let skills = descriptor("skills", "auto_propagate").unwrap();
        assert_eq!(page_for_descriptor(skills), Some("skills"));
        assert_eq!(tui_page_for_descriptor(skills), Some("skills"));
    }

    #[test]
    fn terminal_only_sections_have_a_corresponding_tui_page() {
        for (path, page) in [
            ("diff.split_view", "layout"),
            ("telemetry.enabled", "usage-data"),
            ("status_hooks.enabled", "hooks"),
            ("auth.persist_sessions", "security"),
        ] {
            let (section, field) = path.split_once('.').unwrap();
            let d = descriptor(section, field).unwrap();
            assert_eq!(page_for_descriptor(d), None, "{path}");
            assert_eq!(tui_page_for_descriptor(d), Some(page), "{path}");
        }
    }
}
