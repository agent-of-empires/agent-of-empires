//! Client side of the daemon's suggestions API (`/api/suggestions`): the
//! snapshot and prepare wire types and the [`DaemonClient`] calls that read
//! and act on them.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::StatusCode;
use serde::Deserialize;

use super::{DaemonClient, DaemonClientError, DEFAULT_TIMEOUT};

/// `POST /api/suggestions/start` answers after the create, which can take
/// minutes for a sandbox; `POST /api/sessions` waits as long.
const START_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// A refusal's explanation is bounded before it reaches the screen.
const MAX_REFUSAL_BYTES: usize = 4096;
const MAX_REFUSAL_CHARS: usize = 200;

#[derive(Debug, Clone, Deserialize)]
pub struct Snapshot {
    /// The profile the daemon publishes suggestions under.
    #[serde(default)]
    pub profile: Option<String>,
    /// The daemon that served this snapshot; set by the loader, not the wire.
    #[serde(skip)]
    pub daemon: Option<String>,
    /// The daemon's `pre_trust_agent_folders`; set by the loader, not the wire.
    #[serde(skip)]
    pub pre_trust: Option<bool>,
    pub providers: Vec<Provider>,
    pub items: Vec<Item>,
    #[serde(default)]
    pub prefs: Prefs,
    /// A featured plugin offers suggestions, as the daemon's index says.
    #[serde(default)]
    pub setup_offered: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub show_source_ref: bool,
    pub homepage: bool,
    /// "Show in the sidebar": the web sidebar group and the TUI Home row.
    pub sidebar: bool,
    pub refresh_minutes: u32,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            show_source_ref: true,
            homepage: true,
            sidebar: false,
            refresh_minutes: 15,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Provider {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// Unix seconds of the last report.
    #[serde(default)]
    pub updated_at: Option<i64>,
    #[serde(default)]
    pub refreshing: bool,
    #[serde(default)]
    pub checks: Vec<Check>,
    #[serde(default)]
    pub sources: Vec<Source>,
    #[serde(default)]
    pub fix: Option<Fix>,
    #[serde(default)]
    pub uses_agent: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Fix {
    pub label: String,
}

/// One kind of suggestion a provider declares.
#[derive(Debug, Clone, Deserialize)]
pub struct Source {
    pub criterion: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub variables: Vec<String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// Set to `{ cap, in_flight }` when open items of this kind start on their own.
    #[serde(default)]
    pub auto_start: Option<serde_json::Value>,
}

/// A provider's setup check; `fix` is the plugin's own untrusted advice.
#[derive(Debug, Clone, Deserialize)]
pub struct Check {
    pub status: String,
    #[serde(default)]
    pub fix: String,
}

/// What Start creates an item with, resolved against its Project.
#[derive(Debug, Clone, Deserialize)]
pub struct ItemStart {
    pub agent: String,
    pub view: String,
    #[serde(default)]
    pub worktree: bool,
    #[serde(default)]
    pub sandbox: bool,
    #[serde(default)]
    pub yolo: bool,
    /// The first prompt Start sends; absent when the expanded template is too long.
    #[serde(default)]
    pub prompt: Option<String>,
}

fn enabled_by_default() -> bool {
    true
}

/// The registered Project an item resolves to.
#[derive(Debug, Clone, Deserialize)]
pub struct ResolvedProject {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Item {
    pub provider_id: String,
    pub id: String,
    pub title: String,
    pub reason: String,
    pub source_url: String,
    pub source_ref: String,
    pub preview: String,
    /// The provider's login for the item's author; untrusted provider text.
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub dismissed: bool,
    pub draft: Draft,
    #[serde(default)]
    pub started_session: Option<Started>,
    #[serde(default)]
    pub resolved_project: Option<ResolvedProject>,
    /// The repo the provider links to a Project, as `owner/repo` for GitHub.
    #[serde(default)]
    pub mapping_key: Option<String>,
    #[serde(default)]
    pub start: Option<ItemStart>,
    /// The source closed or changed; the item cannot start.
    #[serde(default)]
    pub stale: bool,
    /// Which declared kind produced the item.
    #[serde(default)]
    pub criterion: String,
    /// Why auto start left the item alone, or that its start failed.
    #[serde(default)]
    pub auto_note: Option<String>,
    /// How the item was hidden; absent when it is not dismissed.
    #[serde(default)]
    pub dismissal: Option<DismissScope>,
    /// Identifies the published occurrence, echoed on a trigger dismissal so a
    /// stale client cannot hide a newer one.
    #[serde(default)]
    pub trigger: Option<String>,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PresetEntry {
    pub provider_id: String,
    pub criterion: String,
    pub preset: serde_json::Map<String, serde_json::Value>,
    pub defaults: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Mapping {
    pub provider_id: String,
    pub mapping_key: String,
    pub projects: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MappingProject {
    pub name: String,
    pub path: String,
}

/// The live Session an item was started as.
#[derive(Debug, Clone, Deserialize)]
pub struct Started {
    pub id: String,
    pub status: String,
    #[serde(default)]
    pub archived: bool,
    /// The exact prompt a one-click Start sent; `None` for a wizard start, a
    /// start that sent none, or a link recorded before the field existed.
    #[serde(default)]
    pub initial_prompt: Option<String>,
    /// `"start"` for a one-click Start; only those may be trashed and started again.
    #[serde(default)]
    pub started_via: Option<String>,
}

impl Started {
    pub fn one_click(&self) -> bool {
        self.started_via.as_deref() == Some("start")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Draft {
    pub prompt: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PreparedProject {
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Prepared {
    pub title: String,
    pub initial_prompt: String,
    /// The agent to run, resolved from the saved preset when one applies, else the profile's.
    pub tool: String,
    /// Whether a saved preset chose `tool`, rather than the profile defaulting it.
    #[serde(default)]
    pub customized: bool,
    pub project: Option<PreparedProject>,
    /// The rest of the repo's mapped Projects, for a worktree Session.
    #[serde(default)]
    pub extra_projects: Vec<PreparedProject>,
    #[serde(default)]
    pub view: Option<String>,
    #[serde(default)]
    pub worktree: bool,
    #[serde(default)]
    pub sandbox: bool,
    #[serde(default)]
    pub yolo: bool,
}

/// What a dismissal hides: the item until the user restores it, or only the
/// occurrence published when they dismissed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DismissScope {
    Item,
    Trigger,
}

impl DismissScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Item => "item",
            Self::Trigger => "trigger",
        }
    }
}

impl DaemonClient {
    fn suggestions_url(&self, path: &str) -> Result<reqwest::Url, DaemonClientError> {
        self.sessions_url
            .join(path)
            .map_err(|_| DaemonClientError::Transport)
    }

    /// Sends `request` with this client's credentials and answers with any
    /// status: suggestion refusals carry typed bodies the caller reads.
    async fn send_suggestion_request(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, DaemonClientError> {
        for (name, value) in &self.credentials {
            request = request.header(name.clone(), value.clone());
        }
        let mut request = request.build().map_err(|_| DaemonClientError::Transport)?;
        if request.timeout().is_none() {
            *request.timeout_mut() = Some(DEFAULT_TIMEOUT);
        }
        self.execute(request, None).await
    }

    /// A non-success answer as an error with its typed code and the daemon's
    /// bounded `message`. A 401 or a finite rejection keeps no body, as in
    /// [`request_response`](DaemonClient::request_response).
    async fn suggestion_refusal(response: reqwest::Response) -> DaemonClientError {
        use super::ApiErrorCode;
        let status = response.status();
        let code = ApiErrorCode::from_headers(status, response.headers(), false);
        let finite = status == StatusCode::UNAUTHORIZED
            || matches!(
                code,
                Some(
                    ApiErrorCode::LifecycleLocked
                        | ApiErrorCode::TrashIncomplete
                        | ApiErrorCode::LifecycleSuperseded
                        | ApiErrorCode::ManagedResumeRefused(_)
                        | ApiErrorCode::SandboxMigrationDeferred
                        | ApiErrorCode::SandboxMigrationFailed
                )
            );
        let message = if finite {
            None
        } else {
            super::decode_json_bounded::<serde_json::Value>(response, MAX_REFUSAL_BYTES)
                .await
                .ok()
                .and_then(|body| body.get("message")?.as_str().map(str::to_owned))
                .map(|message| message.chars().take(MAX_REFUSAL_CHARS).collect())
        };
        DaemonClientError::Status {
            status,
            code,
            body: message.unwrap_or_default(),
            truncated: false,
        }
    }

    async fn suggestion_write(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<(), DaemonClientError> {
        let response = self.send_suggestion_request(request).await?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(Self::suggestion_refusal(response).await)
        }
    }

    /// `GET /api/suggestions`.
    pub async fn suggestions(&self) -> Result<Snapshot, DaemonClientError> {
        let url = self.suggestions_url("suggestions")?;
        self.request_json(self.http.get(url)).await
    }

    pub async fn suggestion_presets(&self) -> Result<Vec<PresetEntry>, DaemonClientError> {
        #[derive(Deserialize)]
        struct Body {
            presets: Vec<PresetEntry>,
        }
        let url = self.suggestions_url("suggestions/presets")?;
        Ok(self.request_json::<Body>(self.http.get(url)).await?.presets)
    }

    pub async fn suggestion_mappings(&self) -> Result<Vec<Mapping>, DaemonClientError> {
        #[derive(Deserialize)]
        struct Body {
            mappings: Vec<Mapping>,
        }
        let url = self.suggestions_url("suggestions/mappings")?;
        Ok(self
            .request_json::<Body>(self.http.get(url))
            .await?
            .mappings)
    }

    pub async fn suggestion_projects(&self) -> Result<Vec<MappingProject>, DaemonClientError> {
        #[derive(Deserialize)]
        struct Body {
            projects: Vec<MappingProject>,
        }
        let url = self.suggestions_url("suggestions/projects")?;
        Ok(self
            .request_json::<Body>(self.http.get(url))
            .await?
            .projects)
    }

    pub async fn set_suggestion_source(
        &self,
        body: &serde_json::Value,
    ) -> Result<(), DaemonClientError> {
        let url = self.suggestions_url("suggestions/sources")?;
        self.suggestion_write(self.http.patch(url).json(body)).await
    }

    pub async fn run_suggestion_fix(
        &self,
        body: serde_json::Value,
    ) -> Result<(), DaemonClientError> {
        let url = self.suggestions_url("suggestions/fix")?;
        self.suggestion_write(self.http.post(url).json(&body)).await
    }

    pub async fn set_suggestion_preset(
        &self,
        body: &serde_json::Value,
    ) -> Result<(), DaemonClientError> {
        let url = self.suggestions_url("suggestions/presets")?;
        self.suggestion_write(self.http.put(url).json(body)).await
    }

    pub async fn set_suggestion_mapping(
        &self,
        body: &serde_json::Value,
    ) -> Result<(), DaemonClientError> {
        let url = self.suggestions_url("suggestions/mappings")?;
        self.suggestion_write(self.http.put(url).json(body)).await
    }

    pub async fn delete_suggestion_mapping(
        &self,
        expected_profile: Option<&str>,
        provider_id: &str,
        mapping_key: &str,
    ) -> Result<(), DaemonClientError> {
        let url = self.suggestions_url("suggestions/mappings")?;
        let mut request = self
            .http
            .delete(url)
            .query(&[("provider_id", provider_id), ("mapping_key", mapping_key)]);
        if let Some(profile) = expected_profile {
            request = request.query(&[("expected_profile", profile)]);
        }
        self.suggestion_write(request).await
    }

    /// `POST /api/suggestions/refresh`. Asks every provider to discover again;
    /// the new items arrive in a later [`suggestions`](Self::suggestions) read.
    pub async fn refresh_suggestions(
        &self,
        expected_profile: Option<&str>,
    ) -> Result<(), DaemonClientError> {
        let url = self.suggestions_url("suggestions/refresh")?;
        self.suggestion_write(
            self.http
                .post(url)
                .json(&serde_json::json!({ "expected_profile": expected_profile })),
        )
        .await
    }

    /// `POST /api/suggestions/{dismiss,undismiss}`. `scope` is sent only for a
    /// trigger dismissal: undismiss restores the item whichever way it was hidden,
    /// and a missing `scope` means a permanent dismissal.
    pub async fn set_suggestion_dismissed(
        &self,
        expected_profile: Option<&str>,
        provider_id: &str,
        id: &str,
        dismissed: bool,
        scope: DismissScope,
        trigger: Option<&str>,
    ) -> Result<(), DaemonClientError> {
        let verb = if dismissed { "dismiss" } else { "undismiss" };
        let mut body = serde_json::json!({
            "expected_profile": expected_profile,
            "provider_id": provider_id,
            "id": id,
        });
        // A permanent dismissal is the default, and an older Daemon rejects a
        // field it does not know, so `scope` travels only when it says something.
        if dismissed && scope == DismissScope::Trigger {
            body["scope"] = scope.as_str().into();
            body["trigger"] = trigger.into();
        }
        let url = self.suggestions_url(&format!("suggestions/{verb}"))?;
        self.suggestion_write(self.http.post(url).json(&body)).await
    }

    /// `PATCH /api/suggestions/prefs` with a partial prefs object.
    pub async fn set_suggestion_prefs(
        &self,
        patch: &serde_json::Value,
    ) -> Result<(), DaemonClientError> {
        let url = self.suggestions_url("suggestions/prefs")?;
        self.suggestion_write(self.http.patch(url).json(patch))
            .await
    }

    /// `PUT /api/suggestions/auto-start`: turns auto start on or off for one kind.
    pub async fn set_suggestion_auto_start(
        &self,
        body: &serde_json::Value,
    ) -> Result<(), DaemonClientError> {
        let url = self.suggestions_url("suggestions/auto-start")?;
        self.suggestion_write(self.http.put(url).json(body)).await
    }

    /// `POST /api/suggestions/prepare`. The New Session prefill for one item.
    pub async fn prepare_suggestion(
        &self,
        expected_profile: Option<&str>,
        provider_id: &str,
        id: &str,
    ) -> Result<Prepared, DaemonClientError> {
        let url = self.suggestions_url("suggestions/prepare")?;
        let body = serde_json::json!({
            "expected_profile": expected_profile,
            "provider_id": provider_id,
            "id": id,
        });
        let response = self
            .send_suggestion_request(self.http.post(url).json(&body))
            .await?;
        if !response.status().is_success() {
            return Err(Self::suggestion_refusal(response).await);
        }
        super::decode_json(response).await
    }

    fn start_request(
        &self,
        body: &serde_json::Value,
    ) -> Result<reqwest::RequestBuilder, DaemonClientError> {
        let url = self.suggestions_url("suggestions/start")?;
        Ok(self.http.post(url).json(body).timeout(START_TIMEOUT))
    }

    /// `POST /api/suggestions/start`. The status and JSON body of the answer,
    /// which carries the typed outcomes (400, 409 and 422) a caller acts on.
    pub async fn start_suggestion(
        &self,
        body: &serde_json::Value,
    ) -> Result<(u16, serde_json::Value), DaemonClientError> {
        let response = self
            .send_suggestion_request(self.start_request(body)?)
            .await?;
        let status = response.status();
        if status.is_success()
            || matches!(
                status,
                StatusCode::BAD_REQUEST | StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY
            )
        {
            let value = super::decode_json::<serde_json::Value>(response)
                .await
                .unwrap_or_default();
            return Ok((status.as_u16(), value));
        }
        Err(Self::suggestion_refusal(response).await)
    }

    /// `POST /api/suggestions/start-batch`: the items start one after another
    /// on the daemon, each answered as `start` would, so each may take as long.
    pub async fn start_suggestions(
        &self,
        body: &serde_json::Value,
        items: usize,
    ) -> Result<Vec<StartBatchAnswer>, DaemonClientError> {
        let url = self.suggestions_url("suggestions/start-batch")?;
        let timeout = START_TIMEOUT * u32::try_from(items).unwrap_or(u32::MAX);
        let response = self
            .send_suggestion_request(self.http.post(url).json(body).timeout(timeout))
            .await?;
        if !response.status().is_success() {
            return Err(Self::suggestion_refusal(response).await);
        }
        Ok(super::decode_json::<StartBatchResults>(response)
            .await?
            .results)
    }
}

/// One item's answer to `POST /api/suggestions/start-batch`: the status and
/// body `start` would have given for it.
#[derive(Debug, Clone, Deserialize)]
pub struct StartBatchAnswer {
    pub provider_id: String,
    pub id: String,
    pub status: u16,
    #[serde(default)]
    pub body: serde_json::Value,
}

#[derive(Deserialize)]
struct StartBatchResults {
    results: Vec<StartBatchAnswer>,
}
