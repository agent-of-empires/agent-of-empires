//! Skills management REST API.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use super::mutation_guard::ElevatedMutationGuard;
use super::{api_error, api_error_with_code_header, AppState};
use crate::daemon::ApiErrorCode;
use crate::session::skills_model::{self, SkillError, SkillProvenance, SkillRoot};

fn skill_error(error: SkillError) -> Response {
    match error {
        SkillError::InvalidInput(message) => {
            api_error(StatusCode::BAD_REQUEST, "invalid_skill", message)
        }
        SkillError::NotFound(message) => {
            api_error(StatusCode::NOT_FOUND, "skill_not_found", message)
        }
        SkillError::Collision(message) => api_error(StatusCode::CONFLICT, "skill_exists", message),
        SkillError::Moved(message) => {
            api_error_with_code_header(ApiErrorCode::SkillRootMoved, message)
        }
        SkillError::Unanswered(message) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "skill_root_unavailable",
            message,
        ),
        SkillError::Io(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("{error:#}"),
        ),
    }
}

fn task_error(error: tokio::task::JoinError) -> Response {
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        error.to_string(),
    )
}

fn source_provenance(roots: &[SkillRoot], source: &str) -> Result<SkillProvenance, String> {
    if source == "aoe-managed" {
        return Ok(SkillProvenance::AoeManaged);
    }
    skills_model::skill_root(roots, source)
        .map(|_| SkillProvenance::External {
            root: source.to_string(),
        })
        .ok_or_else(|| format!("Unknown skill source {source:?}"))
}

async fn host_roots(state: &AppState) -> Result<Vec<SkillRoot>, Response> {
    host_roots_of(state, None).await
}

/// The served profile's roots, refused when `named` is another profile.
async fn host_roots_of(
    state: &AppState,
    named: Option<String>,
) -> Result<Vec<SkillRoot>, Response> {
    let config = state
        .blocking_on_served_profile(move |profile| {
            let served = crate::session::config::effective_profile(profile);
            if let Some(named) = named.filter(|named| *named != served) {
                return Err(api_error(
                    StatusCode::CONFLICT,
                    "profile_not_served",
                    format!(
                        "Nothing was changed: the daemon serves profile {served}, not {named}, \
                         and would use the skills folders of {served}. Run this without -p to \
                         use those."
                    ),
                ));
            }
            Ok(crate::session::config::profile_config::resolve_config_or_warn(&served))
        })
        .await
        .map_err(task_error)??;
    // Off the namespace lock: a store on a hung mount must not block profile changes.
    match tokio::task::spawn_blocking(move || skills_model::host_skill_roots_in(&config)).await {
        Ok(Ok(roots)) => Ok(roots),
        Ok(Err(error)) => Err(skill_error(SkillError::Io(error))),
        Err(error) => Err(task_error(error)),
    }
}

/// `GET /api/skills`: discover skills across every supported host root that answers.
pub async fn list_skills(State(state): State<Arc<AppState>>) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let mut roots = match host_roots(&state).await {
        Ok(roots) => roots,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        let skills = skills_model::discover(&mut roots, &crate::session::get_app_dir()?);
        anyhow::Ok((skills, roots))
    })
    .await;
    match result {
        Ok(Ok((skills, roots))) => Json(json!({
            "skills": skills.into_iter().map(|skill| {
                let provenance_label = skill.provenance.label();
                let writable = skill.provenance.is_writable();
                json!({
                    "directory": skill.directory,
                    "name": skill.name,
                    "description": skill.description,
                    "provenance": skill.provenance,
                    "provenanceLabel": provenance_label,
                    "writable": writable,
                })
            }).collect::<Vec<_>>(),
            "roots": roots,
        }))
        .into_response(),
        Ok(Err(error)) => skill_error(SkillError::Io(error)),
        Err(error) => task_error(error),
    }
}

/// `GET /api/skills/{source}/{directory}`: read one source-qualified skill.
pub async fn read_skill(
    State(state): State<Arc<AppState>>,
    Path((source, directory)): Path<(String, String)>,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let roots = if source == "aoe-managed" {
        Vec::new()
    } else {
        match host_roots(&state).await {
            Ok(roots) => roots,
            Err(response) => return response,
        }
    };
    let provenance = match source_provenance(&roots, &source) {
        Ok(value) => value,
        Err(message) => return api_error(StatusCode::BAD_REQUEST, "invalid_skill_source", message),
    };
    let result = tokio::task::spawn_blocking(move || {
        let app_dir = crate::session::get_app_dir().map_err(SkillError::Io)?;
        skills_model::read_skill(&roots, &app_dir, &provenance, &directory)
    })
    .await;
    match result {
        Ok(Ok(skill)) => Json(skill).into_response(),
        Ok(Err(error)) => skill_error(error),
        Err(error) => task_error(error),
    }
}

#[derive(Deserialize)]
pub struct CreateSkillBody {
    directory: String,
    description: Option<String>,
}

/// `POST /api/skills`: create a new AoE-managed skill.
pub async fn create_skill(
    _guard: ElevatedMutationGuard,
    Json(body): Json<CreateSkillBody>,
) -> Response {
    let directory = body.directory;
    let response_directory = directory.clone();
    let result = tokio::task::spawn_blocking(move || {
        let app_dir = crate::session::get_app_dir().map_err(SkillError::Io)?;
        skills_model::create_skill(&app_dir, &directory, body.description.as_deref())
    })
    .await;
    mutation_response(result, "skill created", &response_directory, true)
}

#[derive(Deserialize)]
pub struct EditSkillBody {
    content: String,
}

/// `PUT /api/skills/{directory}`: edit an AoE-managed skill.
pub async fn edit_skill(
    _guard: ElevatedMutationGuard,
    Path(directory): Path<String>,
    Json(body): Json<EditSkillBody>,
) -> Response {
    let edited = directory.clone();
    let result = tokio::task::spawn_blocking(move || {
        let app_dir = crate::session::get_app_dir().map_err(SkillError::Io)?;
        skills_model::edit_skill(&app_dir, &directory, &body.content)
    })
    .await;
    mutation_response(result, "skill updated", &edited, false)
}

/// `DELETE /api/skills/{directory}`: delete an AoE-managed skill.
pub async fn delete_skill(
    _guard: ElevatedMutationGuard,
    Path(directory): Path<String>,
) -> Response {
    let removed = directory.clone();
    let result = tokio::task::spawn_blocking(move || {
        let app_dir = crate::session::get_app_dir().map_err(SkillError::Io)?;
        skills_model::delete_skill(&app_dir, &directory)
    })
    .await;
    mutation_response(result, "skill removed", &removed, false)
}

#[derive(Default, Deserialize)]
pub struct AdoptSkillBody {
    destination: Option<String>,
    /// The source root's `location` when the user reviewed the skill.
    location: Option<String>,
    /// Refuse unless the daemon serves this profile.
    profile: Option<String>,
}

/// `POST /api/skills/{source}/{directory}/adopt`: copy an external skill into
/// the AoE-managed store.
pub async fn adopt_skill(
    _guard: ElevatedMutationGuard,
    State(state): State<Arc<AppState>>,
    Path((source, directory)): Path<(String, String)>,
    Json(body): Json<AdoptSkillBody>,
) -> Response {
    let roots = match host_roots_of(&state, body.profile).await {
        Ok(roots) => roots,
        Err(response) => return response,
    };
    let provenance = match source_provenance(&roots, &source) {
        Ok(value) => value,
        // The adopt itself says that a reviewed root is gone.
        Err(_) if body.location.is_some() => SkillProvenance::External {
            root: source.clone(),
        },
        Err(message) => return api_error(StatusCode::BAD_REQUEST, "invalid_skill_source", message),
    };
    let (adopted, requested) = (provenance.clone(), directory.clone());
    let result = tokio::task::spawn_blocking(move || {
        let app_dir = crate::session::get_app_dir().map_err(SkillError::Io)?;
        skills_model::adopt_skill(
            &roots,
            &app_dir,
            &provenance,
            &directory,
            body.destination.as_deref(),
            body.location.as_deref(),
        )
    })
    .await;
    match result {
        Ok(Ok((directory, location))) => {
            tracing::info!(target: "session.skills", %directory, source = ?adopted, "skill adopted");
            (
                StatusCode::CREATED,
                Json(json!({ "ok": true, "directory": directory, "location": location })),
            )
                .into_response()
        }
        Ok(Err(error)) => {
            tracing::warn!(target: "session.skills", %source, directory = %requested, ?error, "skill adopt failed");
            skill_error(error)
        }
        Err(error) => task_error(error),
    }
}

#[derive(Default, Deserialize)]
pub struct SyncSkillsBody {
    /// Roots to reconcile. Omitted or empty means every known root, which is
    /// what "share with all agents" does.
    #[serde(default)]
    roots: Vec<String>,
    /// Skills the caller has explicitly asked AoE to take over, overwriting a
    /// skill AoE does not manage or a propagated copy edited in place. Empty
    /// means overwrite nothing, which is the default and what every automatic
    /// sync uses.
    #[serde(default)]
    replace: Vec<String>,
    /// When non-empty, reconcile only these skills. This is what makes sharing
    /// a single skill a single-skill operation rather than a full sync whose
    /// report is filtered afterwards.
    #[serde(default)]
    directories: Vec<String>,
    /// Root id to the `location` it had when the user reviewed it. The sync is refused when
    /// one of them has moved, so `replace` cannot overwrite a skill nobody looked at.
    #[serde(default)]
    locations: HashMap<String, String>,
    /// Refuse unless the daemon serves this profile.
    profile: Option<String>,
}

/// `POST /api/skills/sync`: reconcile the managed store into agent skills dirs.
///
/// Returns one outcome per skill per root rather than failing on the first
/// conflict: a destination AoE does not own is a normal result the user needs to
/// see, not an error that should abandon the remaining roots.
pub async fn sync_skills(
    _guard: ElevatedMutationGuard,
    State(state): State<Arc<AppState>>,
    Json(body): Json<SyncSkillsBody>,
) -> Response {
    let known = match host_roots_of(&state, body.profile).await {
        Ok(known) => known,
        Err(response) => return response,
    };
    for root in &body.roots {
        // The sync itself says that a reviewed root is gone.
        if skills_model::skill_root(&known, root).is_none() && !body.locations.contains_key(root) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_skill_source",
                format!("Unknown skill root {root:?}"),
            );
        }
    }
    let (roots, directories) = (body.roots.clone(), body.directories.clone());
    let result = tokio::task::spawn_blocking(move || {
        let app_dir = crate::session::get_app_dir().map_err(SkillError::Io)?;
        let options = skills_model::SyncOptions {
            replace: body.replace.into_iter().collect(),
            only: body.directories.into_iter().collect(),
            ..skills_model::SyncOptions::default()
        };
        skills_model::sync_roots(&known, &app_dir, &body.roots, &body.locations, &options)
    })
    .await;
    match result {
        Ok(Ok(outcomes)) => {
            tracing::info!(target: "session.skills", ?roots, ?directories, outcomes = outcomes.len(), "skills synced");
            Json(json!({ "ok": true, "outcomes": outcomes })).into_response()
        }
        Ok(Err(error)) => {
            tracing::warn!(target: "session.skills", ?roots, ?directories, ?error, "skill sync failed");
            skill_error(error)
        }
        Err(error) => task_error(error),
    }
}

/// `echo_directory` keeps the create response's `directory` field; other mutations answer `null`.
fn mutation_response(
    result: Result<Result<(), SkillError>, tokio::task::JoinError>,
    message: &'static str,
    directory: &str,
    echo_directory: bool,
) -> Response {
    match result {
        Ok(Ok(())) => {
            tracing::info!(target: "session.skills", %directory, source = "aoe-managed", "{message}");
            let directory = echo_directory.then_some(directory);
            Json(json!({ "ok": true, "directory": directory })).into_response()
        }
        Ok(Err(error)) => {
            tracing::warn!(target: "session.skills", %directory, ?error, "{message} failed");
            skill_error(error)
        }
        Err(error) => task_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn roots_follow_the_served_profiles_agent_config_dir() {
        let guard = crate::session::test_support::isolate_app_dir();
        let moved = guard.path().join("moved");
        crate::session::create_profile("default").unwrap();
        crate::session::create_profile("test").unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let exported = guard.path().join("exported");
        let variable = format!("CLAUDE_CONFIG_DIR={}", exported.display());

        for (toml, store) in [
            (
                format!("[session.agent_config_dir]\nclaude = {moved:?}\n"),
                &moved,
            ),
            (format!("environment = [{variable:?}]\n"), &exported),
        ] {
            crate::session::config::profile_config::save_profile_config(
                "test",
                &toml::from_str(&toml).unwrap(),
            )
            .unwrap();

            let roots = host_roots(&state).await.unwrap();

            let claude = skills_model::skill_root(&roots, "claude-user").unwrap();
            let expected = guard
                .path()
                .canonicalize()
                .unwrap()
                .join(store.file_name().unwrap())
                .join("skills");
            assert_eq!(claude.dir, expected, "{toml}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_write_for_another_location_or_profile_is_refused() {
        let guard = crate::session::test_support::isolate_app_dir();
        crate::session::create_profile("default").unwrap();
        crate::session::create_profile("test").unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let app_dir = crate::session::get_app_dir().unwrap();
        skills_model::create_skill(&app_dir, "review", None).unwrap();
        let use_store = |name: &str| {
            let store = guard.path().join(name);
            let skill = store.join("skills/review/SKILL.md");
            std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
            let own = format!("---\nname: review\ndescription: {name}\n---\n");
            std::fs::write(&skill, &own).unwrap();
            let config = format!("[session.agent_config_dir]\nclaude = {store:?}\n");
            crate::session::config::profile_config::save_profile_config(
                "test",
                &toml::from_str(&config).unwrap(),
            )
            .unwrap();
            (skill, own)
        };
        use_store("seen");
        let roots = host_roots(&state).await.unwrap();
        let seen = &skills_model::skill_root(&roots, "claude-user")
            .unwrap()
            .location;
        let (skill, own) = use_store("moved");

        let sync = serde_json::from_value(json!({
            "roots": ["claude-user"], "replace": ["review"], "locations": { "claude-user": seen },
        }));
        let synced = sync_skills(
            ElevatedMutationGuard,
            State(state.clone()),
            Json(sync.unwrap()),
        )
        .await;
        assert_eq!(synced.status(), StatusCode::CONFLICT);
        for refusing in [json!({ "location": seen }), json!({ "profile": "default" })] {
            let mut adopt: AdoptSkillBody = serde_json::from_value(refusing).unwrap();
            adopt.destination = Some("copy".into());
            let adopted = adopt_skill(
                ElevatedMutationGuard,
                State(state.clone()),
                Path(("claude-user".into(), "review".into())),
                Json(adopt),
            )
            .await;
            assert_eq!(adopted.status(), StatusCode::CONFLICT);
        }
        // A root that the current settings no longer have was reviewed too.
        for (locations, status) in [
            (json!({ "gone-user": seen }), StatusCode::CONFLICT),
            (json!({}), StatusCode::BAD_REQUEST),
        ] {
            let gone = json!({ "roots": ["gone-user"], "locations": locations });
            let gone = Json(serde_json::from_value(gone).unwrap());
            let synced = sync_skills(ElevatedMutationGuard, State(state.clone()), gone).await;
            assert_eq!(synced.status(), status);
        }
        assert_eq!(std::fs::read_to_string(skill).unwrap(), own);
        assert!(!app_dir.join("skills/copy").exists());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_folder_that_never_answers_holds_up_nothing_else() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let app_dir = crate::session::get_app_dir().unwrap();
        skills_model::create_skill(&app_dir, "mine", None).unwrap();
        let home = dirs::home_dir().unwrap();
        for dir in [".claude/skills", ".gemini/skills"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        skills_model::hang_for_test(&home.join(".claude/skills"));
        let json = |response: Response| async {
            let body = axum::body::to_bytes(response.into_body(), 65536).await;
            serde_json::from_slice::<serde_json::Value>(&body.unwrap()).unwrap()
        };

        let body = json(list_skills(State(state.clone())).await).await;
        assert_eq!(body["skills"][0]["directory"], "mine");
        for root in body["roots"].as_array().unwrap() {
            let silent = ["claude-user", "opencode-claude"].contains(&root["id"].as_str().unwrap());
            assert_eq!(root["unanswered"], silent, "{root}");
            assert_eq!(root["exists"], root["id"] == "gemini-user", "{root}");
        }

        let sync = Json(SyncSkillsBody::default());
        let body = json(sync_skills(ElevatedMutationGuard, State(state.clone()), sync).await).await;
        for outcome in body["outcomes"].as_array().unwrap() {
            let silent = outcome["root"] == "claude-user";
            assert_eq!(outcome["status"], if silent { "error" } else { "created" });
        }
        assert!(home.join(".gemini/skills/mine/SKILL.md").exists());
        let source = Path(("claude-user".to_string(), "theirs".to_string()));
        let adopt = Json(AdoptSkillBody::default());
        let adopted = adopt_skill(ElevatedMutationGuard, State(state.clone()), source, adopt).await;
        assert_eq!(adopted.status(), StatusCode::SERVICE_UNAVAILABLE);

        let path = || Path("mine".to_string());
        let read = read_skill(
            State(state.clone()),
            Path(("aoe-managed".into(), "mine".into())),
        )
        .await;
        assert_eq!(read.status(), StatusCode::OK);
        let content = "---\nname: mine\ndescription: d\n---\n".to_string();
        let body = Json(EditSkillBody { content });
        let edited = edit_skill(ElevatedMutationGuard, path(), body).await;
        assert_eq!(edited.status(), StatusCode::OK);
        let deleted = delete_skill(ElevatedMutationGuard, path()).await;
        assert_eq!(deleted.status(), StatusCode::OK);
        assert!(!app_dir.join("skills/mine").exists());
    }
}
