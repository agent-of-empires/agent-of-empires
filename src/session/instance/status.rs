//! The `Status` enum, its wire forms, and the passive-status patch peers apply to a row.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Waiting,
    #[default]
    Idle,
    Unknown,
    Stopped,
    Error,
    Starting,
    Deleting,
    Creating,
}

impl Status {
    const ALL: [(Status, &'static str, &'static str); 9] = [
        (Status::Running, "running", "Running"),
        (Status::Waiting, "waiting", "Waiting"),
        (Status::Idle, "idle", "Idle"),
        (Status::Unknown, "unknown", "Unknown"),
        (Status::Stopped, "stopped", "Stopped"),
        (Status::Error, "error", "Error"),
        (Status::Starting, "starting", "Starting"),
        (Status::Deleting, "deleting", "Deleting"),
        (Status::Creating, "creating", "Creating"),
    ];

    fn spellings(self) -> (&'static str, &'static str) {
        let (_, lower, pascal) = Self::ALL[self as usize];
        (lower, pascal)
    }

    /// Lowercase CLI/hook form.
    pub fn as_str(self) -> &'static str {
        self.spellings().0
    }

    /// PascalCase HTTP API form, spelled out so a variant rename cannot change the API.
    pub fn wire_str(self) -> &'static str {
        self.spellings().1
    }

    /// Parses [`Self::wire_str`]; `None` for anything unrecognized, such as a newer daemon's status.
    pub fn from_api_str(s: &str) -> Option<Status> {
        Self::ALL
            .iter()
            .find(|(_, _, pascal)| *pascal == s)
            .map(|(status, _, _)| *status)
    }

    /// Whether the worktree may be mid-use, so an in-place worktree edit must wait.
    pub fn blocks_worktree_edit(self) -> bool {
        matches!(
            self,
            Status::Running
                | Status::Waiting
                | Status::Starting
                | Status::Creating
                | Status::Deleting
        )
    }
}

/// `last_error` for a confirmed-absent pane; rendered as the calm "Stopped" case.
pub const TMUX_SESSION_GONE_ERROR: &str =
    "tmux session is gone. The agent process may have exited or been killed.";

/// Opens the `last_error` of a confirmed-absent pane whose restart is refused, ahead of its remedy.
pub(crate) const TMUX_SESSION_GONE_LEAD: &str = "The tmux session is gone.";

/// The same lead for a tmux server that couldn't be reached.
pub(crate) const TMUX_SERVER_UNREACHABLE_LEAD: &str = "The tmux server could not be reached.";

/// Introduces the remedy a refused restart needs.
pub(crate) const REFUSED_RESTART: &str = "Terminal view can't start this Session again:";

/// Opens the `last_error` of a Terminal handoff that ended because its launch is refused.
pub(crate) const HANDOFF_ENDED: &str = "Terminal view couldn't start this Session";

/// Whether `last_error` is the latch for a confirmed-absent pane. Its text can't tell: a pane can
/// print anything.
pub(crate) fn reports_tmux_session_gone(last_error: &LastError) -> bool {
    last_error.absence() == Some(TmuxAbsence::Gone)
}

/// `last_error` for a sustained unreachable tmux server; not evidence the pane is gone.
pub const TMUX_SERVER_UNREACHABLE_ERROR: &str =
    "tmux server could not be reached. It may be busy or have crashed.";

/// `Unknown` tolerance for a session never confirmed alive; nothing can be blipping.
pub(super) const UNKNOWN_ERROR_WINDOW_NEVER_PRESENT: std::time::Duration =
    std::time::Duration::from_secs(4);

/// `Unknown` tolerance for a confirmed-alive session, above the ~11s blips seen in production.
pub(super) const UNKNOWN_ERROR_WINDOW_CONFIRMED_PRESENT: std::time::Duration =
    std::time::Duration::from_secs(30);

impl Instance {
    /// The status the Daemon reports to Clients. A live pane whose agent cannot report status
    /// reads Running; the stored status stays Unknown so hooks and transitions never see it.
    pub fn shown_status(&self) -> Status {
        if self.is_live_without_detection() {
            Status::Running
        } else {
            self.status
        }
    }

    /// Unknown on a live pane whose agent cannot report status, such as a shell or a custom
    /// agent with neither `agent_detect_as` nor status rules.
    fn is_live_without_detection(&self) -> bool {
        // An archived pane is not polled, so its Unknown says nothing about liveness.
        if self.status != Status::Unknown || self.is_archived() {
            return false;
        }
        let tool = crate::tmux::status_rules::detection_tool(
            &self.source_profile,
            &self.tool,
            &self.detect_as,
        );
        let detected = tool == "prime-agent"
            || crate::tmux::detect::has_manifest(&tool)
            || crate::tmux::status_rules::has_rules(&self.source_profile, &tool)
            || crate::agents::get_agent(&tool).is_some()
            || crate::plugin::bundled_agents::definition(&tool).is_some()
            || crate::plugin::agent_integration::configured(self)
            || (tool != self.tool && crate::plugin::agent_integration::claims_alias(self, &tool));
        !detected
    }
}

/// A passively detected status transition queued for a batched disk write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PassiveStatusPatch {
    pub status: Status,
    pub lifecycle_generation: u64,
    pub idle_entered_at: Option<Timestamp>,
    /// Stays `None` for a never-touched row; idle-reap and freshness sort rely on it.
    pub last_accessed_at: Option<Timestamp>,
}

impl PassiveStatusPatch {
    pub(crate) fn from_instance(inst: &Instance) -> Self {
        Self {
            status: inst.status,
            lifecycle_generation: inst.lifecycle_generation,
            idle_entered_at: inst.idle_entered_at,
            last_accessed_at: inst.last_accessed_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_spellings_match_serde_and_debug() {
        for (status, _, _) in Status::ALL {
            let wire = format!("{status:?}");
            assert_eq!(status.wire_str(), wire);
            assert_eq!(Status::from_api_str(&wire), Some(status));
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                format!("\"{}\"", status.as_str())
            );
            assert_eq!(
                serde_json::from_str::<Status>(&format!("\"{}\"", status.as_str())).unwrap(),
                status
            );
            assert_eq!(Status::from_api_str(status.as_str()), None);
        }
        assert_eq!(Status::from_api_str(""), None);
        assert_eq!(Status::from_api_str("Hibernating"), None);
    }

    #[test]
    fn only_an_agent_without_detection_shows_unknown_as_running() {
        let cases = [
            ("my-shell", "", Status::Unknown, Status::Running),
            ("my-shell", "", Status::Idle, Status::Idle),
            ("my-shell", "claude", Status::Unknown, Status::Unknown),
            ("claude", "", Status::Unknown, Status::Unknown),
        ];
        for (tool, detect_as, status, want) in cases {
            let mut inst = Instance::new("s", "/tmp");
            inst.source_profile = "live-without-detection-test".into();
            inst.tool = tool.into();
            inst.detect_as = detect_as.into();
            inst.status = status;
            assert_eq!(inst.shown_status(), want, "{tool} {detect_as:?} {status:?}");
            let row = crate::server::api::sessions::session_response_from_instance(&inst);
            assert_eq!(
                row.status,
                want.wire_str(),
                "{tool} {detect_as:?} {status:?}"
            );
            assert_eq!(inst.status, status);
        }
        let mut archived = Instance::new("s", "/tmp");
        archived.tool = "my-shell".into();
        archived.status = Status::Unknown;
        archived.archived_at = Some(crate::time::Timestamp::now());
        assert_eq!(archived.shown_status(), Status::Unknown, "archived");
    }

    /// A plugin that owns the detection alias can leave Unknown, so it stays Unknown.
    #[test]
    #[serial_test::serial]
    fn a_plugin_claimed_detection_alias_keeps_unknown() {
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"
id = "acme.alias"
name = "Alias"
version = "1.0.0"
api_version = 31
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "alias-agent"
command = "alias-agent"
provider_versions = ["^18"]
"#,
        )
        .unwrap();
        let _registry =
            crate::plugin::install_test_registry(vec![crate::plugin::registry::LoadedPlugin {
                manifest,
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: crate::plugin::registry::ValidationState::Local,
                source: None,
                dir: None,
                manifest_hash: String::new(),
                granted: true,
            }]);
        for (detect_as, want) in [("alias-agent", Status::Unknown), ("", Status::Running)] {
            let mut inst = Instance::new("s", "/tmp");
            inst.source_profile = "live-without-detection-test".into();
            inst.tool = "own-agent".into();
            inst.detect_as = detect_as.into();
            inst.status = Status::Unknown;
            assert_eq!(inst.shown_status(), want, "{detect_as:?}");
        }
    }
}
