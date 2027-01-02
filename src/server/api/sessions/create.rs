//! Session creation: validation, hooks, idempotency, restart sync.

use super::*;

/// A failed on_create hook in the words the TUI and local owners have always seen. It keeps
/// its cause, so the Web dashboard can still name a Repo hook; no `source`, so `{:#}` doesn't
/// repeat the cause the text already includes.
#[derive(Debug, thiserror::Error)]
#[error("{text}")]
pub(crate) struct CreateHookFailed {
    text: String,
    pub(crate) cause: anyhow::Error,
    /// The commands came from the approved repo config, not global or profile config.
    pub(crate) from_repo: bool,
}

impl CreateHookFailed {
    pub(crate) fn new(error: anyhow::Error, origin_hint: Option<&str>, from_repo: bool) -> Self {
        let hint = origin_hint
            .map(|hint| format!("\n{hint}"))
            .unwrap_or_default();
        Self {
            text: format!("on_create hook failed: {error:#}{hint}"),
            cause: error,
            from_repo,
        }
    }

    /// The error for a failed on_create run. A cancelled create stays a cancel, so it is
    /// answered and kept out of the replay map as one.
    pub(crate) fn wrap(
        error: anyhow::Error,
        origin_hint: Option<&str>,
        from_repo: bool,
    ) -> anyhow::Error {
        if error.is::<crate::server::session_service::CreationCancelled>() {
            return error;
        }
        Self::new(error, origin_hint, from_repo).into()
    }
}

/// Hard cap on one `idempotency_key`'s length, so a request cannot persist an
/// arbitrarily large string. This bounds key SIZE, not the number of distinct
/// keys; entry count is bounded separately by the pruning in
/// `AppState::idempotency_lock`.
const IDEMPOTENCY_KEY_MAX_LEN: usize = 200;

/// Find a prior session created with the given `idempotency_key`. Scans all
/// instances, including trashed, so a retry against a soft-deleted session
/// still returns it rather than creating a duplicate; a hard-deleted
/// (physically removed) session falls through to a fresh create, a
/// documented, accepted limitation for this "nice-to-have" item.
pub(super) fn find_by_idempotency_key<'a>(
    instances: &'a [Instance],
    key: &str,
) -> Option<&'a Instance> {
    instances
        .iter()
        .find(|i| i.idempotency_key.as_deref() == Some(key))
}

pub(super) fn create_body_uses_worktree(body: &CreateSessionBody) -> bool {
    body.worktree_enabled || body.worktree_branch.is_some()
}

pub(super) fn create_body_combines_scratch_and_worktree(body: &CreateSessionBody) -> bool {
    body.scratch && create_body_uses_worktree(body)
}

/// A fork refusal plus the index in `parents` of the row it is about, so the
/// remedy names the row the refusal was decided on. `None` when no row
/// carries the id.
pub(super) type ForkDenial = (crate::session::ForkDenied, Option<usize>);

pub(super) fn resolve_create_fork_seed(
    parent_id: &str,
    structured: bool,
    parents: &[crate::session::Instance],
) -> Result<crate::session::ForkSeed, ForkDenial> {
    if structured {
        return Ok(crate::session::ForkSeed::Structured {
            parent_acp_session_id: parent_id.to_string(),
            origin: merged_origin(parent_id, parents),
            source_id: None,
            source_store: None,
        });
    }
    let (index, parent) = elect_fork_parent(parent_id, parents)?;
    crate::session::fork::terminal_fork_seed(
        Some(parent),
        crate::session::capture::generate_session_uuid(),
        &parents[index],
    )
    .map_err(|denied| (denied, Some(index)))
}

/// The first record of `parent_id`, keeping the folder of every other row's too, so a retry is
/// held to any of them. Rows that disagree were refused by [`origins_disagree`].
fn merged_origin(
    parent_id: &str,
    parents: &[crate::session::Instance],
) -> Option<crate::session::AcpOrigin> {
    let mut origins = parents
        .iter()
        .filter_map(|row| row.acp_origin_of(parent_id));
    let mut merged = origins.next()?.clone();
    for origin in origins {
        for (store, transcript_root) in origin.recorded_stores() {
            let first = merged.store.as_deref() == Some(store)
                && merged.transcript_root.as_ref() == transcript_root;
            if !first
                && !merged.other_stores.iter().any(|other| {
                    other.store.as_path() == store
                        && other.transcript_root.as_ref() == transcript_root
                })
            {
                merged.other_stores.push(crate::session::RecordedStore {
                    store: store.to_path_buf(),
                    transcript_root: transcript_root.cloned(),
                });
            }
        }
    }
    Some(merged)
}

/// Whether two rows recorded different origins for `parent_id`, which leaves no way to tell
/// which one the user forked. A row without a record says nothing.
pub(super) fn origins_disagree(parent_id: &str, parents: &[crate::session::Instance]) -> bool {
    let mut origins = parents
        .iter()
        .filter_map(|row| row.acp_origin_of(parent_id));
    // Every pair: a path-only record agrees with two that contradict each other.
    while let Some(origin) = origins.next() {
        if !origin.agrees_with(origin) || origins.clone().any(|other| !origin.agrees_with(other)) {
            return true;
        }
    }
    false
}

pub(super) fn fork_parent<'a>(
    parent_id: &str,
    structured: bool,
    parents: &'a [crate::session::Instance],
) -> Option<&'a crate::session::Instance> {
    if structured {
        parents
            .iter()
            .filter(|row| row.acp_session_id.as_deref() == Some(parent_id))
            .min_by(|a, b| a.id.cmp(&b.id))
    } else {
        elect_fork_parent(parent_id, parents)
            .ok()
            .map(|(index, _)| &parents[index])
    }
}

fn elect_fork_parent<'a>(
    parent_id: &str,
    parents: &'a [crate::session::Instance],
) -> Result<(usize, crate::session::ForkParentRef<'a>), ForkDenial> {
    // The candidate is the conversation the row carries, which for a pinned row
    // is the pinned id, not the one `agent_session_id` still names, so the id is
    // read off the candidate. A row carrying another id, or none of its own, is
    // dropped without materialising anything.
    //
    // Several rows can record that one id, and `Storage::load()` returns them in
    // file order, so what a refusal names cannot come from arrival: candidates
    // are ranked by how admissible they are, a qualified row over an
    // unattributed one over one nothing qualifies, ties break on the lowest
    // `id` the store holds, and qualified rows naming different conversations
    // refuse whichever of them the tie-break elects.
    let mut chosen: Option<(usize, crate::session::ForkParentRef<'_>)> = None;
    let mut disagreeing = false;
    for (index, parent) in parents.iter().enumerate() {
        // A row whose native identity cannot be resolved names no conversation
        // a fork could name, so it is dropped like one carrying another id.
        let Some(candidate) = parent
            .fork_parent_ref()
            .ok()
            .flatten()
            .filter(|candidate| candidate.session_id() == Some(parent_id))
        else {
            continue;
        };
        let admissible = candidate.admissibility();
        let Some((chosen_index, elected)) = chosen else {
            chosen = Some((index, candidate));
            continue;
        };
        let elected_admissible = elected.admissibility();
        if admissible == 0 && elected_admissible == 0 {
            disagreeing |= candidate.binding().and_then(|binding| binding.key())
                != elected.binding().and_then(|binding| binding.key());
        }
        if admissible < elected_admissible
            || (admissible == elected_admissible && parent.id < parents[chosen_index].id)
        {
            chosen = Some((index, candidate));
        }
    }
    let (index, parent) = chosen.ok_or((crate::session::ForkDenied::NoParentSession, None))?;
    if disagreeing {
        return Err((crate::session::ForkDenied::NoParentSession, Some(index)));
    }
    Ok((index, parent))
}

/// Whether an id names something. ACP ids are opaque, so an explicit Structured create keeps
/// any non-empty one; otherwise a blank one is none.
fn names_an_id(view: Option<crate::session::View>, id: &str) -> bool {
    match view {
        Some(crate::session::View::Structured) => !id.is_empty(),
        _ => !id.trim().is_empty(),
    }
}

/// The `fork_from` parent a create names.
fn fork_from_id(body: &CreateSessionBody) -> Option<&str> {
    body.fork_from
        .as_deref()
        .filter(|id| names_an_id(body.view, id))
}

pub(super) fn create_body_has_conflicting_sources(body: &CreateSessionBody) -> bool {
    [
        body.import_acp_session_id
            .as_deref()
            .is_some_and(|id| names_an_id(body.view, id)),
        fork_from_id(body).is_some(),
        body.fork_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty()),
    ]
    .into_iter()
    .filter(|named| *named)
    .count()
        > 1
}

/// What a fork takes from a sandboxed source.
struct SandboxedForkSource {
    sandbox: super::cli_create::InheritedSandbox,
    /// Only for a Structured view fork: a Terminal view one takes these with its seed.
    structured: Option<StructuredForkSource>,
}

struct StructuredForkSource {
    parent: Box<Instance>,
    origin: crate::session::AcpOrigin,
}

impl StructuredForkSource {
    fn still_selects(&self, row: &Instance) -> bool {
        let parent = &self.parent;
        row.id == parent.id
            && row.effective_profile() == parent.effective_profile()
            && row.lifecycle_generation == parent.lifecycle_generation
            && row.sandbox_store_generation == parent.sandbox_store_generation
            && row.is_sandboxed()
            && row.is_structured()
            && row.tool == parent.tool
            && row.agent_name == parent.agent_name
            && row.acp_establishment == parent.acp_establishment
            && row.acp_session_id == parent.acp_session_id
            && row.selected_acp_target().ok() == parent.selected_acp_target().ok()
            && row.acp_origin.as_ref() == Some(&self.origin)
            && !row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
    }
}

fn structured_fork_source_changed() -> axum::response::Response {
    api_error(
        StatusCode::CONFLICT,
        "fork_source_unavailable",
        "The session you forked no longer holds that conversation. Fork it again.",
    )
}

fn non_blank(id: &Option<String>) -> Option<String> {
    id.as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn refuse_own_sandbox_settings(body: &CreateSessionBody) -> Result<(), axum::response::Response> {
    let own: Vec<&str> = [
        ("`sandbox: false`", body.sandbox == Some(false)),
        ("a sandbox image", non_blank(&body.sandbox_image).is_some()),
        ("extra env", !body.extra_env.is_empty()),
        ("hook env", !body.hook_env.is_empty()),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect();
    if own.is_empty() {
        return Ok(());
    }
    Err(api_error(
        StatusCode::BAD_REQUEST,
        "fork_unsupported",
        format!(
            "A fork of a sandboxed session takes that session's sandbox, image and env, but this request also sets {}. Nothing was created. Leave that out and fork again.",
            own.join(", ")
        ),
    ))
}

async fn stored_fork_parents(
    state: &Arc<AppState>,
    profile: String,
) -> Result<Vec<Instance>, axum::response::Response> {
    let file_watch = state.file_watch.clone();
    match tokio::task::spawn_blocking(move || {
        crate::session::Storage::new(&profile, file_watch)?.load()
    })
    .await
    {
        Ok(Ok(parents)) => Ok(parents),
        _ => Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            "Cannot load conversation provenance",
        )),
    }
}

/// [`sandboxed_fork_source`] for a Terminal view fork asked into a sandbox. It takes only from a
/// sandboxed source whose agent names its conversation file; the seed judges every other one.
async fn sandboxed_terminal_fork_source(
    state: &Arc<AppState>,
    body: &CreateSessionBody,
) -> Result<Option<SandboxedForkSource>, axum::response::Response> {
    if body.sandbox != Some(true) {
        return Ok(None);
    }
    let source_id = non_blank(&body.fork_session_id);
    let parent_id = non_blank(&body.fork_from);
    let rows = if let Some(id) = &source_id {
        let rows = state.instances.read().await;
        rows.iter().filter(|row| row.id == *id).cloned().collect()
    } else if parent_id.is_some() {
        let profile = body
            .profile
            .clone()
            .unwrap_or_else(|| state.served_profile().to_string());
        stored_fork_parents(state, profile).await?
    } else {
        return Ok(None);
    };
    let (tool, path) = (body.tool.clone(), body.path.clone());
    let new_folder = body.scratch || create_body_uses_worktree(body);
    let checked = tokio::task::spawn_blocking(move || {
        let source = match &parent_id {
            Some(parent) if source_id.is_none() => fork_parent(parent, false, &rows),
            _ => rows.first(),
        }
        .filter(|row| {
            row.is_sandboxed() && crate::session::fork::named_conversation_execution(row).is_some()
        })?;
        let refusal = crate::session::conversation_carry::terminal_fork_source_refusal(
            source,
            &tool,
            std::path::Path::new(&path),
            new_folder,
        );
        Some(refusal.map(|()| super::cli_create::InheritedSandbox::from(source)))
    })
    .await
    .map_err(|error| {
        tracing::error!(target: "http.api.sessions", %error, "fork source check failed");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Internal server error",
        )
    })?;
    let Some(sandbox) = checked
        .transpose()
        .map_err(|reason| api_error(StatusCode::BAD_REQUEST, "fork_unsupported", reason))?
    else {
        return Ok(None);
    };
    if body.cli.is_none() {
        refuse_own_sandbox_settings(body)?;
    }
    Ok(Some(SandboxedForkSource {
        sandbox,
        structured: None,
    }))
}

/// The sandboxed session a fork copies, or `None` when the source runs on the host or no row
/// records it. For a Structured view fork, any host row recording a `fork_from` conversation
/// makes it a host one.
async fn sandboxed_fork_source(
    state: &Arc<AppState>,
    body: &CreateSessionBody,
) -> Result<Option<SandboxedForkSource>, axum::response::Response> {
    if body.view != Some(crate::session::View::Structured) {
        return sandboxed_terminal_fork_source(state, body).await;
    }
    let parent_id = fork_from_id(body).map(str::to_owned);
    let source_id = non_blank(&body.fork_session_id);
    let picked_id = non_blank(&body.fork_source_id);
    let mut rows: Vec<Instance> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| match (&source_id, &parent_id) {
            (Some(id), _) => row.id == *id,
            (None, Some(parent)) => {
                row.acp_session_id.as_ref() == Some(parent)
                    && picked_id.as_ref().is_none_or(|id| row.id == *id)
            }
            (None, None) => false,
        })
        .cloned()
        .collect();
    // A picked row that lost the conversation is refused with the seed, as on the host.
    if rows.is_empty()
        && source_id.is_none()
        && picked_id.is_none()
        && parent_id.is_some()
        && body.sandbox == Some(true)
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "fork_unsupported",
            "This fork wasn't created, because no session has this conversation any more, so it can't be copied into a sandbox. Start a new session instead.",
        ));
    }
    if rows.is_empty() || rows.iter().any(|row| !row.is_sandboxed()) {
        return Ok(None);
    }
    refuse_own_sandbox_settings(body)?;
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    let tool = body.tool.clone();
    let picked = tokio::task::spawn_blocking(move || {
        let mut refusal = None;
        let source = rows.into_iter().find_map(|row| {
            match crate::session::conversation_carry::fork_source_origin(&row) {
                Ok(_) if row.tool != tool => {
                    refusal = Some(FORK_AGENT_MISMATCH);
                    None
                }
                Ok(origin) => Some(SandboxedForkSource {
                    sandbox: (&row).into(),
                    structured: Some(StructuredForkSource {
                        parent: Box::new(row),
                        origin,
                    }),
                }),
                Err(reason) => {
                    refusal.get_or_insert(reason);
                    None
                }
            }
        });
        match (source, refusal) {
            (None, Some(reason)) => Err(reason),
            (source, _) => Ok(source),
        }
    })
    .await;
    match picked {
        Ok(Ok(source)) => Ok(source),
        Ok(Err(reason)) => Err(api_error(
            StatusCode::BAD_REQUEST,
            "fork_unsupported",
            reason,
        )),
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, "fork source check failed");
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Internal server error",
            ))
        }
    }
}

pub(super) async fn resolve_canonical_fork_seed(
    state: &Arc<AppState>,
    body: &CreateSessionBody,
    source_id: &str,
) -> Result<crate::session::ForkSeed, axum::response::Response> {
    let _namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "fork_source_unavailable",
            "The session runtime is not healthy enough to fork from",
        ));
    }
    let lock = state.instance_lock(source_id).await;
    let _guard = lock.lock().await;
    if body.cli.is_some() {
        let (profile, identity) = {
            let instances = state.instances.read().await;
            let source = instances
                .iter()
                .find(|row| row.id == source_id)
                .ok_or_else(session_not_found)?;
            let cache = state
                .runtime_read_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let identity = cache
                .inventory
                .iter()
                .find(|profile| profile.name == source.source_profile)
                .map(|profile| profile.identity)
                .ok_or_else(|| {
                    api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "fork_source_unavailable",
                        "The source session's profile is not loaded",
                    )
                })?;
            (source.source_profile.clone(), identity)
        };
        let worker_state = state.clone();
        let source_id = source_id.to_owned();
        let requested_path = body.path.clone();
        let (source, _lifecycle, same_project) =
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                use crate::session::SessionStore;
                let native = crate::server::session_store::NativeSessionStore::open(
                    worker_state,
                    &profile,
                    None,
                )
                .map_err(|error| error.context(crate::session::NativeStoreUnavailable))?;
                identity
                    .verify_storage(native.storage())
                    .map_err(|error| error.context(crate::session::NativeStoreUnavailable))?;
                let lifecycle = native
                    .storage()
                    .acquire_instance_lifecycle_lock(&source_id)
                    .map_err(|error| error.context(crate::session::NativeStoreUnavailable))?;
                let mut source = native
                    .load()?
                    .into_iter()
                    .find(|row| row.id == source_id)
                    .ok_or(crate::session::SessionGone)?;
                source.source_profile = profile;
                let same_project = std::fs::canonicalize(&source.project_path)?
                    == std::fs::canonicalize(requested_path)?;
                Ok((source, lifecycle, same_project))
            })
            .await
            .map_err(|_| {
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "The fork source could not be read",
                )
            })?
            .map_err(|error| {
                super::lifecycle::lifecycle_rejection(state, &error).unwrap_or_else(|| {
                    api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "fork_source_unavailable",
                        "The source session's store is unavailable",
                    )
                })
            })?;
        if source.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()) {
            return Err(crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::LifecycleLocked,
                "The source session is mid-lifecycle change; retry shortly",
            ));
        }
        if source.effective_profile() != body.profile.as_deref().unwrap_or(&state.served_profile())
            || !same_project
        {
            return Err(api_error(
                StatusCode::CONFLICT,
                "fork_unsupported",
                "A fork must stay in the source session's profile and project",
            ));
        }
        if body.view == Some(crate::session::View::Structured) {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "fork_unsupported",
                "A CLI fork must use the terminal view",
            ));
        }
        return crate::session::fork::terminal_fork_seed(
            source.fork_parent_ref().ok().flatten(),
            crate::session::capture::generate_session_uuid(),
            &source,
        )
        .map_err(|denied| {
            api_error(
                StatusCode::BAD_REQUEST,
                "fork_unsupported",
                denied.user_message(&source.title, &source.id, &source.effective_profile()),
            )
        });
    }
    // Judged for the request's agent, which the checks below hold to the source's.
    let profile = body
        .profile
        .clone()
        .unwrap_or_else(|| state.served_profile().clone());
    let structured_fork_capable = body.view == Some(crate::session::View::Structured)
        && request_structured_fork_capable(&profile, body).await;
    let instances = state.instances.read().await;
    let source = instances
        .iter()
        .find(|row| row.id == source_id)
        .ok_or_else(session_not_found)?;
    if source.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()) {
        return Err(crate::server::api::api_error_with_code_header(
            crate::daemon::ApiErrorCode::LifecycleLocked,
            "The source session is mid-lifecycle change; retry shortly",
        ));
    }
    if source.tool != body.tool
        || body.view.is_some_and(|view| source.runtime != view)
        || (source.is_structured()
            && acp_agent_key(&source.tool, source.agent_name.as_deref())
                != acp_agent_key(&body.tool, body.agent_name.as_deref()))
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "fork_unsupported",
            "A fork must match the source session's tool, view and agent",
        ));
    }
    let structured = source.is_structured();
    let parent_id = if structured {
        if !structured_fork_capable {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "fork_unsupported",
                "This agent cannot fork a structured session",
            ));
        }
        if !crate::session::fork::structured_fork_profile_compatible(
            &source.tool,
            source.agent_name.as_deref(),
            &source.source_profile,
            &profile,
        ) {
            return Err(api_error(
                StatusCode::CONFLICT,
                "fork_unsupported",
                "A fork of this custom agent must stay in the source session's profile",
            ));
        }
        source.acp_session_id.as_deref()
    } else {
        source.agent_session_id.as_deref()
    }
    // ACP ids are opaque; the Terminal grammar guards the agent's fork flag.
    .filter(|id| match structured {
        true => !id.is_empty(),
        false => crate::session::capture::is_valid_session_id(id),
    })
    .ok_or_else(|| {
        api_error(
            StatusCode::BAD_REQUEST,
            "fork_unsupported",
            "The source session has no valid conversation id to fork",
        )
    })?;
    resolve_create_fork_seed(
        parent_id,
        source.is_structured(),
        std::slice::from_ref(source),
    )
    .map_err(|(denied, _)| {
        api_error(
            StatusCode::BAD_REQUEST,
            "fork_unsupported",
            denied.user_message(&source.title, &source.id, &source.effective_profile()),
        )
    })
}

/// The ACP registry key a create request resolves to: an explicit `agent_name`
/// when present, else the tool name. Shared by the capability check and the
/// allowlist check (#3241) so the two cannot judge different agents.
fn acp_agent_key<'a>(tool: &'a str, agent_name: Option<&'a str>) -> &'a str {
    agent_name.filter(|s| !s.is_empty()).unwrap_or(tool)
}

/// The `agent_name` a structured fork of `parent_id` runs, held to the agent of
/// the rows that recorded that conversation as `fork_session_id` holds it. A
/// request naming no agent under the parent's tool inherits the parent's
/// `agent_name`; a parent no row records leaves the request as it is. The error
/// is the refusal's message.
pub(super) fn structured_fork_agent_name(
    rows: &[crate::session::Instance],
    parent_id: &str,
    profile: &str,
    tool: &str,
    agent_name: Option<&str>,
    source_id: Option<&str>,
) -> Result<Option<String>, &'static str> {
    let parents: Vec<_> = rows
        .iter()
        .filter(|row| row.acp_session_id.as_deref() == Some(parent_id))
        .filter(|row| source_id.is_none_or(|id| row.id == id))
        .collect();
    let agent_name = agent_name.filter(|s| !s.is_empty());
    let Some(parent) = parents.first() else {
        return Ok(agent_name.map(str::to_string));
    };
    let parent_key = acp_agent_key(&parent.tool, parent.agent_name.as_deref());
    if parents
        .iter()
        .any(|row| acp_agent_key(&row.tool, row.agent_name.as_deref()) != parent_key)
    {
        return Err(FORK_AGENT_MISMATCH);
    }
    // The rows agree on the agent, so any row under the requested tool names it.
    let agent_name = match agent_name {
        None => parents
            .iter()
            .find(|row| row.tool == tool)
            .and_then(|row| row.agent_name.clone()),
        named => named.map(str::to_string),
    };
    if acp_agent_key(tool, agent_name.as_deref()) != parent_key {
        return Err(FORK_AGENT_MISMATCH);
    }
    if !parents.iter().all(|row| {
        crate::session::fork::structured_fork_profile_compatible(
            &row.tool,
            row.agent_name.as_deref(),
            &row.source_profile,
            profile,
        )
    }) {
        return Err(FORK_PROFILE_MISMATCH);
    }
    Ok(agent_name)
}

const FORK_AGENT_MISMATCH: &str = "A structured fork must run the agent of the session it forks";
const FORK_PROFILE_MISMATCH: &str =
    "A structured fork of a custom agent must stay in the profile of the session it forks";

/// The view a create that names none opens in: the Agent's configured default view when
/// that Agent can run Structured view at all, else terminal. Reads the config the Daemon
/// serves for `profile`, so `aoe add`, the MCP `create_session` tool and every other client
/// resolve it the same way. Whether the adapter is installed is judged by the create itself,
/// which knows the hooks and launch directory the default cannot.
pub(crate) async fn default_view_for(
    profile: &str,
    project_path: &std::path::Path,
    tool: &str,
    agent_name: Option<&str>,
) -> crate::session::View {
    let profile = profile.to_string();
    let project_path = project_path.to_path_buf();
    let tool = tool.to_string();
    let agent_name = agent_name.map(str::to_string);
    let structured = tokio::task::spawn_blocking(move || {
        let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            &profile,
            &project_path,
        );
        // The Agent the create runs, which an explicit ACP `agent_name` can change; an empty
        // one is unset, as the validator and the spawn read it.
        let agent = acp_agent_key(&tool, agent_name.as_deref());
        // A caller that names no view is the command line or an agent's MCP call, so
        // `auto` reads as terminal view here.
        config
            .acp
            .starts_structured_for(agent, crate::session::config::AutoView::Terminal)
            && crate::session::builder::structured::tool_acp_capable(agent, &config)
    })
    .await
    .unwrap_or(false);
    if structured {
        crate::session::View::Structured
    } else {
        crate::session::View::Terminal
    }
}

/// Whether a create names a fork source, which picks its own view rather than the Agent's
/// configured default.
pub(super) fn names_a_fork_source(body: &CreateSessionBody) -> bool {
    fork_from_id(body).is_some()
        || body
            .fork_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
}

/// The view a create that names none opens in. A fork names its source instead, so an omitted
/// view on one stays terminal as it always has and the fork checks then match that view
/// against the source; every other create takes the Agent's configured default.
pub(crate) async fn resolve_omitted_view(
    body: &CreateSessionBody,
    profile: &str,
) -> crate::session::View {
    if names_a_fork_source(body) {
        return crate::session::View::Terminal;
    }
    default_view_for(
        profile,
        std::path::Path::new(&body.path),
        &body.tool,
        body.agent_name.as_deref(),
    )
    .await
}

/// Why a Structured-view create cannot start: its adapter resolves nowhere. Judged in the
/// create's own context, with the hooks and launch directory it will launch with.
async fn missing_structured_adapter(body: &CreateSessionBody, profile: &str) -> Option<String> {
    let profile = profile.to_string();
    let project_path = std::path::PathBuf::from(&body.path);
    // These launch in a directory provisioned later, not `body.path`.
    let launch_dir_known =
        !(body.scratch || create_body_uses_worktree(body) || !body.extra_repo_paths.is_empty());
    let (tool, agent_name) = (body.tool.clone(), body.agent_name.clone());
    let (command_override, sandboxed) = (body.command_override.clone(), body.sandbox == Some(true));
    let (scratch, trust_hooks, skip_on_create) =
        (body.scratch, body.trust_hooks, body.skip_on_create);
    tokio::task::spawn_blocking(move || {
        use crate::session::builder::structured::{
            preparation_hooks_apply, validate_structured_choice, StructuredChoice,
            StructuredChoiceError,
        };
        let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            &profile,
            &project_path,
        );
        let choice = StructuredChoice {
            tool: &tool,
            agent_name: agent_name.as_deref(),
            command_override: &command_override,
            sandboxed,
            project_path: launch_dir_known.then_some(project_path.as_path()),
            // The repository's hooks are merged into `config` whatever their trust.
            preparation_hooks: &|| {
                preparation_hooks_apply(
                    &crate::session::config::profile_config::resolve_config_or_warn(&profile).hooks,
                    &project_path,
                    scratch,
                    trust_hooks,
                    skip_on_create,
                )
            },
        };
        match validate_structured_choice(&choice, &config) {
            Err(StructuredChoiceError::AdapterMissing(msg)) => Some(msg),
            _ => None,
        }
    })
    .await
    .unwrap_or(None)
}

/// True iff the agent can run a structured (ACP) session in this project: a
/// built-in ACP agent in the registry, or a custom tool with a valid
/// `agent_acp_cmd`. Mirrors the post-build capability check (below) so
/// CityHall mode can reject a non-ACP agent up front instead of letting the
/// session silently downgrade to the terminal view. See #7.
pub(crate) fn agent_is_acp_capable(
    profile: &str,
    project_path: &std::path::Path,
    tool: &str,
    agent_name: Option<&str>,
) -> bool {
    let resolved = acp_agent_key(tool, agent_name);
    if crate::acp::AgentRegistry::with_defaults()
        .for_tool(resolved)
        .is_some()
    {
        return true;
    }
    // Keyed off `resolved`, not `tool`: an explicit `agent_name` can point at a
    // different `agent_acp_cmd` entry, so looking up `tool` would report
    // not-capable for an agent that spawns fine.
    let session = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
        profile,
        project_path,
    )
    .session;
    session
        .agent_acp_cmd
        .get(resolved)
        .is_some_and(|cmd| crate::acp::AgentSpec::from_acp_cmd(resolved, cmd).is_ok())
        // A custom agent inheriting a registry-backed base spawns through that
        // base adapter, so report it capable up front.
        || crate::acp::inherited_acp_base(resolved, &session.agent_detect_as).is_some()
}

/// [`crate::session::fork::structured_fork_capable_in`] for a create request's
/// agent, off the async runtime because a custom agent reads config.
async fn request_structured_fork_capable(profile: &str, body: &CreateSessionBody) -> bool {
    let profile = profile.to_string();
    let project_path = std::path::PathBuf::from(&body.path);
    let tool = body.tool.clone();
    let agent_name = body.agent_name.clone();
    tokio::task::spawn_blocking(move || {
        crate::session::fork::structured_fork_capable_in(
            &profile,
            &project_path,
            &tool,
            agent_name.as_deref(),
        )
    })
    .await
    .unwrap_or(false)
}

pub(super) fn missing_plugin_message(
    registry: &crate::plugin::PluginRegistry,
    tool: &str,
) -> Option<String> {
    let featured = crate::plugin::featured::FeaturedIndex::load().ok()?;
    let hint = crate::plugin::agent_integration::agent_availability(registry, &featured, tool)
        .install_hint()?;
    Some(format!(
        "Agent '{tool}' needs its plugin. Install it with: {hint}"
    ))
}

/// Whether `tool` names a configured, built-in or plugin agent for a create.
pub(crate) fn session_tool_identity(
    tool: &str,
    profile: &str,
    project_path: &std::path::Path,
) -> bool {
    validate_session_tool_identity(tool, profile, project_path)
}

/// The first free pool account for a structured host session on `tool`, `tool` itself
/// included. `None` when `tool` is not in the pool or no account is free.
pub(crate) async fn first_free_pool_account(
    state: &Arc<AppState>,
    tool: &str,
    profile: &str,
    project_path: &str,
) -> Option<String> {
    let mut probe = crate::session::Instance::new("", project_path);
    probe.tool = tool.to_owned();
    probe.source_profile = profile.to_owned();
    probe.runtime = crate::session::View::Structured;
    let store = Arc::clone(&state.acp_event_store);
    tokio::task::spawn_blocking(move || {
        crate::server::acp_reconciler::first_free_account_blocking(&store, &probe)
    })
    .await
    .ok()
    .flatten()
}

/// Whether a create naming `tool` pins the session to that failover account. A fork or import,
/// or a session with its own launch command (`keeps`), stays on whichever pool account it names.
async fn pins_account(tool: &str, profile: &str, keeps: bool) -> bool {
    let (tool, profile) = (tool.to_owned(), profile.to_owned());
    tokio::task::spawn_blocking(move || {
        let config = crate::session::config::profile_config::resolve_config_or_warn(&profile);
        if keeps {
            crate::session::account_pool::is_pooled(&config, &tool)
        } else {
            crate::session::account_pool::pins(&config, &tool)
        }
    })
    .await
    .unwrap_or(false)
}

pub(crate) fn validate_session_tool_identity(
    tool: &str,
    profile: &str,
    project_path: &std::path::Path,
) -> bool {
    if crate::agents::get_agent(tool).is_some() {
        return true;
    }

    match crate::session::config::repo_config::resolve_config_with_repo(profile, project_path) {
        Ok(config) => {
            let custom_agents = config
                .session
                .custom_agents
                .iter()
                .filter(|(_, command)| !command.trim().is_empty())
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>();
            config
                .session
                .custom_agents
                .get(tool)
                .is_some_and(|command| !command.trim().is_empty())
                || crate::plugin::agent_integration::agent_command(tool, custom_agents).is_some()
        }
        Err(e) => {
            tracing::warn!(
                "Failed to resolve config while validating session tool '{}': {e}",
                tool
            );
            false
        }
    }
}

/// Missing approval for repository hooks, including all commands it would cover.
#[derive(Debug)]
pub(crate) struct HooksNeedTrust {
    pub(crate) on_create: Vec<String>,
    pub(crate) on_launch: Vec<String>,
    pub(crate) on_destroy: Vec<String>,
    pub(crate) needs_mcp_trust: bool,
}

impl std::fmt::Display for HooksNeedTrust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Repository hooks require trust before this session can be created"
        )
    }
}

impl std::error::Error for HooksNeedTrust {}

#[derive(Debug, thiserror::Error)]
#[error("Repository trust review changed")]
pub(crate) struct CreationTrustChanged;

pub async fn cancel_creation(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    // A creation publishes its id and its Reserving event before it writes the
    // row, so the stored-row check cannot see it and would refuse the cancel
    // with 403. In CityHall mode that creation is this client's own, and
    // therefore structured by policy, so cancelling it stays in policy.
    if !state.session_service.has_active_creation(&id) {
        if let Some(response) = cityhall_block_non_structured(&state, &id).await {
            return response;
        }
    }
    if state.session_service.cancel_creation(&id) {
        tracing::info!(target: "session.create", session = %id, "creation cancelled");
        // The acknowledgement is a mutation response like any other, so the
        // caller can fence it against the snapshot it was applied at.
        let cursor = state
            .runtime
            .snapshot(&state)
            .await
            .map(|snapshot| snapshot.value.cursor.clone());
        match cursor {
            Ok(cursor) => crate::server::runtime::mutation_response(&cursor, StatusCode::ACCEPTED),
            Err(error) => {
                tracing::debug!(target: "server.runtime", %error, "runtime snapshot failed");
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
        }
    } else {
        crate::server::api::api_error_with_code_header(
            crate::daemon::ApiErrorCode::CreationNotPending,
            "No creation is in flight for this request",
        )
    }
}

/// `GET /api/sessions/{id}/creation`: `409 create_outcome_unknown` when the
/// row is still `Creating` with no create behind it, as a Daemon restart
/// leaves it; `204` otherwise. Unlike create progress it needs no
/// `idempotency_key`, which plugin and MCP creates may not send.
pub async fn creation_outcome(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    // A create registers before it adds its row and drops the registration only after the row
    // leaves Creating, so: Creating, then unregistered, then still Creating is an orphan.
    let creating = || async {
        state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.status == Status::Creating)
    };
    let Some(was_creating) = creating().await else {
        return crate::server::api::session_not_found();
    };
    if was_creating
        && !state.session_service.has_active_creation(&id)
        && creating().await == Some(true)
    {
        return crate::server::api::api_error_with_code_header(
            crate::daemon::ApiErrorCode::CreateOutcomeUnknown,
            "This session's creation did not finish, so whether it was created is unknown.",
        );
    }
    StatusCode::NO_CONTENT.into_response()
}

fn read_creation_trust(
    project_path: &std::path::Path,
    scratch: bool,
) -> anyhow::Result<crate::session::config::repo_config::RepoTrust> {
    use crate::session::config::repo_config::{self, RepoTrust, TrustSurface};
    if scratch {
        Ok(RepoTrust {
            project_path: String::new(),
            hooks: TrustSurface::Absent,
            mcp: TrustSurface::Absent,
        })
    } else {
        repo_config::check_repo_trust(project_path)
    }
}

fn creation_trust_fingerprint(
    base: &crate::session::HooksConfig,
    trust: &crate::session::config::repo_config::RepoTrust,
) -> crate::daemon::CreationTrustFingerprint {
    crate::session::config::repo_config::creation_trust_fingerprint(base, trust)
}

/// The redacted one-line summaries of the repo's MCP servers, for the trust dialog.
fn mcp_summaries(
    mcp: crate::session::config::repo_config::TrustSurface<
        Vec<crate::session::mcp::project_mcp::ProjectMcpServer>,
    >,
) -> Vec<String> {
    use crate::session::config::repo_config::TrustSurface;
    match mcp {
        TrustSurface::Trusted(servers)
        | TrustSurface::NeedsTrust {
            config: servers, ..
        } => servers
            .iter()
            .map(|server| server.redacted_summary())
            .collect(),
        TrustSurface::Absent => Vec::new(),
    }
}

/// What Start must show before it may create a Session in `path`.
pub(crate) struct StartTrust {
    pub(crate) fingerprint: crate::daemon::CreationTrustFingerprint,
    pub(crate) merged_hooks: crate::session::HooksConfig,
    pub(crate) hooks_need_trust: bool,
    pub(crate) mcp_need_trust: bool,
    pub(crate) mcp_summaries: Vec<String>,
}

/// The trust review of a plain (non-scratch) creation in `path`, as
/// `POST /api/sessions/review` computes it.
pub(crate) fn review_start_trust(
    profile: &str,
    path: &std::path::Path,
) -> anyhow::Result<StartTrust> {
    use crate::session::config::repo_config::{self, TrustSurface};
    anyhow::ensure!(path.is_dir(), "Project path does not exist");
    let base = crate::session::resolve_config(profile)?.hooks;
    let trust = read_creation_trust(path, false)?;
    let repo_hooks = match &trust.hooks {
        TrustSurface::Trusted(hooks) | TrustSurface::NeedsTrust { config: hooks, .. } => {
            hooks.clone()
        }
        TrustSurface::Absent => Default::default(),
    };
    let (hooks_need_trust, mcp_need_trust) = (trust.hooks.needs_trust(), trust.mcp.needs_trust());
    Ok(StartTrust {
        fingerprint: creation_trust_fingerprint(&base, &trust),
        hooks_need_trust,
        mcp_need_trust,
        mcp_summaries: mcp_summaries(trust.mcp),
        merged_hooks: repo_config::apply_repo_hook_overrides(base, &repo_hooks),
    })
}

pub async fn review_creation_trust(
    State(state): State<Arc<AppState>>,
    body: Result<
        Json<crate::daemon::CreationTrustRequest>,
        axum::extract::rejection::JsonRejection,
    >,
) -> axum::response::Response {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if state.cityhall_mode {
        return crate::server::api::cityhall_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let _namespace = state.profile_namespace.read().await;
    if !matches!(
        *state.canonical_health.read().await,
        crate::daemon::RuntimeHealth::Healthy
    ) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    // Unaddressed reads use the served profile; an explicit profile overrides it.
    let profile = match body.profile {
        Some(profile) => profile,
        None => state.served_profile().to_string(),
    };
    let titles: Vec<String> = state
        .instances
        .read()
        .await
        .iter()
        .map(|row| row.title.clone())
        .collect();
    let result = tokio::task::spawn_blocking(
        move || -> anyhow::Result<crate::daemon::CreationTrustReview> {
            use crate::session::config::repo_config::{self, TrustSurface};
            anyhow::ensure!(!profile.is_empty(), "Missing profile");
            let profile = crate::session::resolve_existing_profile(&profile)?;
            let path = std::path::Path::new(&body.path);
            if !body.scratch && !path.is_dir() {
                return Err(crate::session::builder::BuildRefusal::WorkingDirMissing(
                    body.path.clone(),
                )
                .into());
            }
            let base = crate::session::resolve_config(&profile)?.hooks;
            let trust = read_creation_trust(path, body.scratch)?;
            let fingerprint = creation_trust_fingerprint(&base, &trust);
            let hooks_need_trust = trust.hooks.needs_trust();
            let mcp_need_trust = trust.mcp.needs_trust();
            let repo_hooks = match trust.hooks {
                TrustSurface::Trusted(hooks) | TrustSurface::NeedsTrust { config: hooks, .. } => {
                    hooks
                }
                TrustSurface::Absent => Default::default(),
            };
            let mcp_summaries = mcp_summaries(trust.mcp);
            let (suggested_title, worktree_path_id) =
                if let Some(branch) = body.generated_worktree_branch {
                    anyhow::ensure!(
                        !body.scratch && !branch.trim().is_empty(),
                        "Generated title needs a worktree branch"
                    );
                    let config = repo_config::resolve_config_with_repo(&profile, path)?;
                    let token = uuid::Uuid::new_v4().to_string();
                    let refs: Vec<&str> = titles.iter().map(String::as_str).collect();
                    let title = crate::session::builder::generated_worktree_title(
                        path,
                        &branch,
                        body.create_new_branch,
                        &config,
                        &refs,
                        &token[..8],
                    )?;
                    (Some(title), Some(token))
                } else {
                    (None, None)
                };
            Ok(crate::daemon::CreationTrustReview {
                fingerprint,
                merged_hooks: repo_config::apply_repo_hook_overrides(base, &repo_hooks),
                repo_hooks,
                mcp_summaries,
                hooks_need_trust,
                mcp_need_trust,
                suggested_title,
                worktree_path_id,
            })
        },
    )
    .await;
    match result {
        Ok(Ok(review)) => Json(review).into_response(),
        Ok(Err(error)) => {
            tracing::warn!(target: "http.api.sessions", error = %error, "Creation trust review refused");
            if matches!(
                error.downcast_ref(),
                Some(crate::session::builder::BuildRefusal::WorkingDirMissing(_))
            ) {
                return crate::server::api::text_error_with_code_header(
                    crate::daemon::ApiErrorCode::WorkingDirMissing,
                    error.to_string(),
                );
            }
            (StatusCode::BAD_REQUEST, error.to_string()).into_response()
        }
        Err(error) => {
            tracing::error!(target: "http.api.sessions", error = %error, "Creation trust review worker failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Creation trust review failed; see the daemon log",
            )
                .into_response()
        }
    }
}

/// Creation hooks captured before worktree provisioning.
#[derive(Debug)]
pub(crate) struct CreateHookPlan {
    /// Already merged against the canonical config snapshot.
    pub(crate) hooks: Option<crate::session::config::repo_config::ResolvedHooks>,
    /// Approved hashes to persist before provisioning; absent when no new trust is needed.
    pub(crate) trust_write: Option<(Option<String>, Option<String>)>,
    mcp_refresh_review: Option<crate::daemon::CreationTrustFingerprint>,
    /// Repo hooks replace global and profile ones per type, so this is per type too.
    pub(crate) on_create_from_repo: bool,
    /// The caller chose to create without setup: no `on_create` hook runs.
    skip_on_create: bool,
}

impl CreateHookPlan {
    /// Applies the caller's skip choice; true when it skips `on_create` commands.
    pub(crate) fn apply_skip_on_create(&mut self, skip: bool) -> bool {
        let skipped = skip && !self.on_create().is_empty();
        self.skip_on_create = skip;
        skipped
    }

    pub(crate) fn on_create(&self) -> &[String] {
        if self.skip_on_create {
            return &[];
        }
        self.hooks
            .as_ref()
            .map_or(&[], |hooks| &hooks.hooks().on_create)
    }
}

/// Resolve hooks under the caller’s explicit approval or skip decision.
pub(crate) fn resolve_create_hook_plan(
    profile: &str,
    base: &crate::session::HooksConfig,
    project_path: &std::path::Path,
    scratch: bool,
    trust_hooks_requested: Option<bool>,
    expected_review: Option<&crate::daemon::CreationTrustFingerprint>,
) -> anyhow::Result<CreateHookPlan> {
    use crate::session::config::repo_config::{self, TrustSurface};

    let trust = read_creation_trust(project_path, scratch)?;
    let review = creation_trust_fingerprint(base, &trust);
    if expected_review.is_some_and(|expected| *expected != review) {
        return Err(CreationTrustChanged.into());
    }
    if trust_hooks_requested == Some(true) && expected_review.is_none() {
        return Err(CreationTrustChanged.into());
    }

    // MCP is gated at spawn; an omitted decision refuses unapproved hooks only.
    if trust.hooks.needs_trust() && trust_hooks_requested.is_none() {
        // Approval covers every hook type, not just on_create.
        let merged = match &trust.hooks {
            TrustSurface::Trusted(h) | TrustSurface::NeedsTrust { config: h, .. } => {
                repo_config::apply_repo_hook_overrides(base.clone(), h)
            }
            TrustSurface::Absent => base.clone(),
        };
        return Err(anyhow::Error::new(HooksNeedTrust {
            on_create: merged.on_create,
            on_launch: merged.on_launch,
            on_destroy: merged.on_destroy,
            needs_mcp_trust: trust.mcp.needs_trust(),
        }));
    }

    let repo_hooks = match &trust.hooks {
        TrustSurface::Trusted(h) => Some(h),
        TrustSurface::NeedsTrust { config, .. } if trust_hooks_requested == Some(true) => {
            Some(config)
        }
        _ => None,
    };
    let trust_write = if trust_hooks_requested == Some(true) {
        let hooks_hash = match &trust.hooks {
            TrustSurface::NeedsTrust { hash, .. } => Some(hash.clone()),
            _ => None,
        };
        let mcp_hash = match &trust.mcp {
            TrustSurface::NeedsTrust { hash, .. } => Some(hash.clone()),
            _ => None,
        };
        if hooks_hash.is_some() || mcp_hash.is_some() {
            Some((hooks_hash, mcp_hash))
        } else {
            None
        }
    } else {
        None
    };
    let on_create_from_repo = repo_hooks.is_some_and(|hooks| !hooks.on_create.is_empty());
    let repo_root = repo_hooks.map(|_| std::path::Path::new(&trust.project_path));
    let merged = repo_hooks
        .map(|hooks| repo_config::apply_repo_hook_overrides(base.clone(), hooks))
        .unwrap_or_else(|| base.clone());
    let hooks = repo_config::ResolvedHooks::from_merged(profile, repo_root, merged);
    Ok(CreateHookPlan {
        hooks,
        trust_write,
        mcp_refresh_review: (!trust.mcp.needs_trust() || trust_hooks_requested == Some(true))
            .then_some(review),
        on_create_from_repo,
        skip_on_create: false,
    })
}

/// Run the planned `on_create` hooks (#2066) with streamed error-tail capture.
/// `progress`, when present, receives the live command and output for the
/// requesting surface; either way the executor's terminal-detach
/// (credential-prompt suppression) applies.
pub(crate) fn run_create_hooks(
    instance: &mut Instance,
    plan: &CreateHookPlan,
    store: &dyn crate::session::SessionStore,
    cancel: &tokio_util::sync::CancellationToken,
    progress: Option<&dyn Fn(crate::session::config::repo_config::HookProgress)>,
) -> anyhow::Result<()> {
    use crate::session::config::repo_config;

    if plan.on_create().is_empty() {
        return Ok(());
    }

    let hook_env = repo_config::lifecycle_env_vars(instance);
    if instance.sandbox_info.is_some() {
        // The create's cancel reaches a missing image's pull, which may be shared.
        instance
            .ensure_container_with_hook_in(store, cancel, None, Instance::mint_before_start_env)
            .map_err(|error| {
                crate::server::session_service::CreationCancelled::or_error(cancel, error)
            })?;
        let workdir = instance.hook_container_workdir(plan.on_create_from_repo);
        if let Some(sandbox) = instance.sandbox_info.as_ref() {
            repo_config::execute_hooks_in_container_streamed(
                plan.on_create(),
                &sandbox.container_name,
                &workdir,
                progress,
                &hook_env,
            )?;
        }
    } else {
        let workdir = instance.hook_workdir(plan.on_create_from_repo);
        let refresh = plan
            .mcp_refresh_review
            .as_ref()
            .filter(|_| plan.on_create_from_repo)
            .and_then(|review| {
                repo_config::ProjectMcpRefresh::prepare(workdir, review)
                    .inspect_err(|error| {
                        tracing::warn!(path = %workdir.display(), %error, "could not check MCP trust before creation hooks");
                    })
                    .ok()
                    .flatten()
            });
        repo_config::execute_hooks_streamed(plan.on_create(), workdir, progress, &hook_env)?;
        if let Err(error) = refresh.map_or(Ok(()), repo_config::ProjectMcpRefresh::finish) {
            tracing::warn!(path = %workdir.display(), %error, "could not refresh MCP trust after creation hooks");
        }
    }
    Ok(())
}

/// CityHall structured-target gate for per-session lifecycle / metadata routes.
/// CityHall only ever creates structured sessions and `list_sessions` hides
/// everything else, so a mutation must refuse any non-structured target (or an
/// unknown id): otherwise a locked-down client could enumerate a pre-existing
/// plain/terminal session (from the TUI, `aoe add`, or another client on the
/// same daemon) and respawn it (re-running its stored `command_override` host
/// binary via `build_host_command`), destroy it, or edit it. Returns the
/// canonical CityHall 403 (never a 404, so the mode does not leak which ids
/// exist); `None` in normal mode or for a genuine structured target. See #7.
pub(crate) async fn cityhall_block_non_structured(
    state: &AppState,
    id: &str,
) -> Option<axum::response::Response> {
    if !state.cityhall_mode {
        return None;
    }
    let is_structured_target = state
        .instances
        .read()
        .await
        .iter()
        .find(|i| i.id == id)
        .is_some_and(|i| i.is_structured());
    (!is_structured_target).then(crate::server::api::cityhall_response)
}

/// Plural [`cityhall_block_non_structured`]: refuse unless EVERY id resolves to
/// a structured session this mode created. Used by multi-session teardown
/// (`delete_workspace`), which acts on all ids, not just the owner. See #7.
pub(super) async fn cityhall_block_any_non_structured(
    state: &AppState,
    ids: &[String],
) -> Option<axum::response::Response> {
    if !state.cityhall_mode {
        return None;
    }
    let instances = state.instances.read().await;
    let all_structured = ids.iter().all(|id| {
        instances
            .iter()
            .find(|i| &i.id == id)
            .is_some_and(|i| i.is_structured())
    });
    (!all_structured).then(crate::server::api::cityhall_response)
}

/// Query params for `POST /api/sessions`. `wait=ready` blocks the response
/// until the new session's status leaves `Starting` (or a bounded timeout
/// elapses), so a caller that sends a message immediately after create
/// doesn't race the agent's own startup. See #3156. Its progress route
/// takes `wait=session_id`.
#[derive(Deserialize)]
pub struct CreateSessionQuery {
    pub wait: Option<String>,
}

/// Bound on `?wait=ready` and the progress route's `?wait=session_id`: how long
/// either blocks before answering with what it has.
const WAIT_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn current_instance(state: &Arc<AppState>, id: &str) -> Option<Instance> {
    state
        .instances
        .read()
        .await
        .iter()
        .find(|i| i.id == id)
        .cloned()
}

/// Blocks until `id`'s status leaves `Starting`, or `timeout` elapses.
/// Subscribes to `status_tx` before checking current state, so a transition
/// that lands between the subscribe and the first check is still queued on
/// the receiver rather than lost; the direct check covers a transition that
/// already happened before subscribing. On `Lagged`, falls back to
/// re-reading live state rather than trusting the (possibly stale) broadcast
/// position. Returns `None` only if the instance vanished outright.
pub(super) async fn wait_until_left_starting(
    state: &Arc<AppState>,
    id: &str,
    timeout: std::time::Duration,
) -> Option<Instance> {
    let mut rx = state.status_tx.subscribe();

    let initial = current_instance(state, id).await?;
    if initial.status != Status::Starting {
        return Some(initial);
    }

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return current_instance(state, id).await;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(change)) => {
                if change.instance_id == id && change.new != Status::Starting {
                    return current_instance(state, id).await;
                }
                // Different session, or re-entered Starting: keep waiting.
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                match current_instance(state, id).await {
                    Some(inst) if inst.status != Status::Starting => return Some(inst),
                    Some(_) => continue,
                    None => return None,
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return current_instance(state, id).await;
            }
            Err(_elapsed) => return current_instance(state, id).await,
        }
    }
}

/// The primary link a create holds until it settles: `(origin, Session id, in-flight mark)`.
pub(super) type SuggestionLink = (
    crate::session::SuggestionOrigin,
    String,
    crate::plugin::suggestions::Starting,
);

/// Claims the primary link of the suggestion a Session starts from. A second
/// start of the same item is refused with 409 `already_started`.
pub(super) async fn claim_suggestion_link(
    state: &Arc<AppState>,
    origin: Option<&crate::session::SuggestionOrigin>,
    session_id: &str,
    via: crate::plugin::suggestions::StartedVia,
    auto_start: Option<&crate::plugin::suggestions::AutoOrigin>,
) -> Result<Option<SuggestionLink>, axum::response::Response> {
    use crate::plugin::suggestions::Claim;
    let (Some(origin), Some(host)) = (origin, state.plugin_host.clone()) else {
        return Ok(None);
    };
    let Some(profile) = origin.profile.clone() else {
        return Ok(None);
    };
    let instances = Arc::clone(&state.instances);
    let cityhall = state.cityhall_mode;
    let starting = crate::plugin::suggestions::mark_starting(session_id);
    let (item, claim_id) = (origin.clone(), session_id.to_owned());
    let auto_start = auto_start.cloned();
    let claimed = tokio::task::spawn_blocking(move || {
        // Liveness is read under the instances lock the claim holds, so a Session
        // a concurrent start just recorded cannot be judged gone.
        let rows = instances.blocking_read();
        // Read on the claim's own connection and profile; a failed lookup leaves
        // the source unset.
        let mut source_url = None;
        let claim = host.with_suggestions_db(|conn, _current| {
            let claim = crate::plugin::suggestions::claim_link(
                conn,
                &profile,
                &item.provider_id,
                &item.id,
                crate::plugin::suggestions::Start {
                    session_id: &claim_id,
                    via,
                    auto_start: auto_start.as_ref(),
                },
                &|id| rows.iter().any(|i| i.id == id && !i.is_trashed()),
            )?;
            if matches!(claim, Claim::Won) {
                if let Some(provider) = crate::plugin::suggestions::providers()
                    .into_iter()
                    .find(|p| p.id == item.provider_id)
                {
                    let source = crate::plugin::suggestions::item_source(
                        conn, &profile, &provider, &item.id,
                    );
                    match source {
                        Ok(url) => source_url = url,
                        Err(error) => tracing::warn!(
                            target: "plugin.suggestions",
                            %error,
                            "could not read the claimed item's source"
                        ),
                    }
                }
            }
            Ok::<_, rusqlite::Error>(claim)
        })?;
        // The holder's id is named only to a caller that can see that Session, by
        // the rule the Suggestions feed and the session list use. One still being
        // created has no row to judge, so CityHall is not told its id.
        let visible = match &claim {
            Claim::Won => true,
            Claim::Starting(_) => !cityhall,
            Claim::Session(id) => rows
                .iter()
                .any(|i| i.id == *id && (!cityhall || i.is_structured())),
            Claim::Stale => false,
        };
        Ok::<_, rusqlite::Error>((claim, visible, source_url))
    })
    .await;
    let conflict = |message: &str, holder: String, visible: bool| {
        let mut body = serde_json::json!({ "error": "already_started", "message": message });
        if visible {
            body["session_id"] = holder.into();
        }
        (StatusCode::CONFLICT, Json(body)).into_response()
    };
    match claimed {
        Ok(Ok((Claim::Won, _, source_url))) => Ok(Some((
            crate::session::SuggestionOrigin {
                source_url,
                ..origin.clone()
            },
            session_id.to_owned(),
            starting,
        ))),
        Ok(Ok((Claim::Session(holder), visible, _))) => Err(conflict(
            "This suggestion already has a Session",
            holder,
            visible,
        )),
        Ok(Ok((Claim::Starting(holder), visible, _))) => Err(conflict(
            "This suggestion is already starting",
            holder,
            visible,
        )),
        Ok(Ok((Claim::Stale, _, _))) => Err(api_error(
            StatusCode::CONFLICT,
            "stale_suggestion",
            "Suggestion is no longer open; refresh and retry",
        )),
        Ok(Err(error)) => Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            error.to_string(),
        )),
        Err(error) => Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            error.to_string(),
        )),
    }
}

/// Marks the claimed Session created, or frees the link when the create failed
/// (`created` is false).
pub(super) async fn settle_suggestion_link(
    state: &Arc<AppState>,
    link: Option<&SuggestionLink>,
    created: bool,
) {
    let (Some((origin, session_id, _)), Some(host)) = (link, state.plugin_host.clone()) else {
        return;
    };
    let Some(profile) = origin.profile.clone() else {
        return;
    };
    let (origin, session_id) = (origin.clone(), session_id.clone());
    let settled = tokio::task::spawn_blocking(move || {
        host.with_suggestions_db(|conn, _| {
            let settle = if created {
                crate::plugin::suggestions::settle_link
            } else {
                crate::plugin::suggestions::release_link
            };
            settle(conn, &profile, &origin.provider_id, &session_id)
        })
    })
    .await;
    match settled {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(target: "plugin.suggestions", %error, "could not update a suggestion link");
        }
        Err(error) => {
            tracing::warn!(target: "plugin.suggestions", %error, "suggestion link task failed");
        }
    }
}

/// Counts a Session started from a suggestion, by how it started and by the item's kind.
async fn record_suggestion_start(
    state: &Arc<AppState>,
    origin: &crate::session::SuggestionOrigin,
    wizard: bool,
) {
    use crate::telemetry::feature_use::{record, FeatureUse};
    record(if wizard {
        FeatureUse::SuggestStartChanges
    } else {
        FeatureUse::SuggestStart
    });
    let (Some(host), Some(provider)) = (
        state.plugin_host.clone(),
        crate::plugin::suggestions::providers()
            .into_iter()
            .find(|p| p.id == origin.provider_id),
    ) else {
        return;
    };
    let id = origin.id.clone();
    let criterion = tokio::task::spawn_blocking(move || {
        host.with_suggestions_db(|conn, profile| {
            crate::plugin::suggestions::find_item_with_mapping(conn, profile, &provider, &id)
        })
    })
    .await;
    if let Ok(Ok(Some((item, _)))) = criterion {
        crate::telemetry::suggestions::record_kind(&origin.provider_id, &item.criterion);
    }
}

pub async fn create_session(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<CreateSessionQuery>,
    session: Option<axum::Extension<crate::server::auth::AuthenticatedBrowserSession>>,
    local: Option<axum::Extension<crate::server::principal::Principal>>,
    request_id: Option<axum::Extension<crate::server::router::RequestId>>,
    headers: axum::http::HeaderMap,
    body: Result<Json<CreateSessionBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    let local_owner = crate::server::principal::authorize(
        local.as_deref(),
        crate::server::principal::Capability::CreateHookDetail,
    );
    // The router always sets it; a direct call (tests) still gets a loggable one.
    let reference = request_id.map_or_else(|| uuid::Uuid::new_v4().to_string(), |id| id.0 .0);
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    let level_elevated = crate::server::auth::handler_elevated(
        &state,
        session.as_deref(),
        crate::server::principal::authorize(
            local.as_deref(),
            crate::server::principal::Capability::SkipElevation,
        ),
    )
    .await;
    let wait_ready = query.wait.as_deref() == Some("ready");
    let prompt_origin = crate::server::api::prompt_origin(&headers);
    create_session_with(
        state,
        local_owner,
        &reference,
        wait_ready,
        body,
        CreateOrigin {
            level_elevated,
            ..CreateOrigin::wizard(prompt_origin)
        },
    )
    .await
}

/// Where a create comes from: what attributes its first prompt and how a suggestion
/// link it claims is recorded.
pub(crate) struct CreateOrigin {
    /// A structured session's first prompt, delivered once its worker runs.
    pub(crate) initial_turn: Option<crate::server::session_spawn::InitialTurn>,
    /// Attributes the body's own `initial_prompt` when no `initial_turn` is given.
    pub(crate) prompt_origin: crate::daemon::PromptOrigin,
    pub(crate) via: crate::plugin::suggestions::StartedVia,
    /// Set when auto start asked for this create, recorded against the Session
    /// so the kind's in-flight limit counts it.
    pub(crate) auto_start: Option<crate::plugin::suggestions::AutoOrigin>,
    /// Whether the caller may set a session's `mcp_access`; a fresh create that sets one without
    /// it is refused, after any replay of the same key has been answered.
    pub(crate) level_elevated: bool,
    /// Asks whether the scoped caller may still create at this level under this parent, once the
    /// create holds its key lock.
    pub(crate) level_check: Option<LevelCheck>,
    /// The caller did not choose a sandbox, so the body's `false` gives way to the default.
    pub(crate) sandbox_omitted: bool,
    /// When the create was requested; a batch shares one so its creates share one fetch.
    pub(crate) requested: Option<std::time::Instant>,
}

pub(crate) type LevelCheck = Box<
    dyn FnOnce(
            aoe_daemon_client::McpAccess,
            Option<String>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send,
>;

impl CreateOrigin {
    /// A create whose prompt, if any, is the body's, and whose link is a wizard start.
    pub(crate) fn wizard(prompt_origin: crate::daemon::PromptOrigin) -> Self {
        Self {
            initial_turn: None,
            prompt_origin,
            via: crate::plugin::suggestions::StartedVia::Wizard,
            auto_start: None,
            level_elevated: true,
            level_check: None,
            sandbox_omitted: false,
            requested: None,
        }
    }
}

/// `POST /api/sessions` once the caller is authorized and the body parsed, for a surface
/// that builds the body itself. `local_owner` sees hook failure detail, `reference` names
/// the request in failure logs and responses, and `wait_ready` is `?wait=ready`.
pub(crate) async fn create_session_with(
    state: Arc<AppState>,
    local_owner: bool,
    reference: &str,
    wait_ready: bool,
    mut body: CreateSessionBody,
    origin: CreateOrigin,
) -> axum::response::Response {
    let CreateOrigin {
        initial_turn,
        prompt_origin: body_prompt_origin,
        via,
        auto_start,
        level_elevated,
        level_check,
        sandbox_omitted,
        requested,
    } = origin;
    // Judged on the view as requested, before an omitted one is resolved.
    if body.view != Some(crate::session::View::Structured) {
        for id in [&mut body.fork_from, &mut body.import_acp_session_id] {
            *id = id
                .take()
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty());
        }
    }
    if let Some(key) = body.idempotency_key.as_deref() {
        if key.is_empty() || key.len() > IDEMPOTENCY_KEY_MAX_LEN {
            return api_error(
                StatusCode::BAD_REQUEST,
                "validation_failed",
                format!("idempotency_key must be 1-{IDEMPOTENCY_KEY_MAX_LEN} characters"),
            );
        }
    }

    body.initial_prompt = crate::session::compose_initial_prompt(
        body.initial_prompt.as_deref(),
        body.issue_text.as_deref(),
    );
    if body
        .initial_prompt
        .as_deref()
        .is_some_and(|prompt| prompt.trim().is_empty())
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "initial_prompt must not be blank",
        );
    }
    if body
        .initial_prompt
        .as_deref()
        .is_some_and(|prompt| prompt.len() > crate::session::MAX_INITIAL_PROMPT_BYTES)
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "initial_prompt exceeds 64 KiB",
        );
    }

    if body.suggestion.as_ref().is_some_and(|s| {
        [&s.provider_id, &s.id]
            .iter()
            .any(|v| v.trim().is_empty() || v.len() > aoe_plugin_api::suggestions::MAX_KEY_BYTES)
    }) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "suggestion ids must be non-empty and within the key size limit",
        );
    }

    // Idempotency first: a known key is answered from its result, replayed failure or
    // restart fence before any validation that reads mutable state (profiles, agents,
    // projects), which could otherwise turn a retry of an unknown outcome into a verdict.
    // The per-key lock is held across the check-and-create so two concurrent requests
    // sharing a new key cannot both scan-miss and create.
    let _idempotency_guard = if let Some(key) = body.idempotency_key.as_deref() {
        let lock = state.idempotency_lock(key).await;
        let guard = lock.lock_owned().await;
        let existing = {
            let instances = state.instances.read().await;
            find_by_idempotency_key(&instances, key).map(|inst| {
                (
                    inst.id.clone(),
                    inst.status == crate::session::Status::Creating,
                )
            })
        };
        if let Some((id, unfinished)) = existing {
            if unfinished {
                if let Some(failure) = state.create_progress.recent_failure(key) {
                    return create_failure_response(failure);
                }
                return crate::server::api::api_error_with_code_header(crate::daemon::ApiErrorCode::CreateOutcomeUnknown,
                    "The prior creation is not finalized. Check its outcome before launching it again.");
            }
            return created_session_response(&state, &id, Vec::new(), StatusCode::OK).await;
        }
        if let Some(failure) = state.create_progress.recent_failure(key) {
            return create_failure_response(failure);
        }
        if body
            .retry_origin
            .as_deref()
            .is_some_and(|origin| origin != state.create_progress.boot_id())
        {
            return crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::CreateOutcomeUnknown,
                "The server restarted before confirming this session, so whether it was created is unknown. Check the session list before launching it again.",
            );
        }
        // Forgetting a live failure would let its retry run the create again, so a full
        // replay map refuses new keyed creates instead.
        if !state.create_progress.has_failure_capacity() {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "create_failures_full",
                "Too many recent failed session creates; try again later.",
            );
        }
        Some(guard)
    } else {
        None
    };
    if !level_elevated && body.mcp_access.is_some_and(|level| !level.is_inherit()) {
        return crate::server::api::api_error_with_code_header(
            crate::daemon::ApiErrorCode::ElevationRequired,
            "setting a session's aoe tools reach needs a recent passphrase",
        );
    }
    if let Some(check) = level_check {
        let level = body.mcp_access.unwrap_or_default();
        if !check(level, body.parent_session_id.clone()).await {
            return api_error(
                StatusCode::FORBIDDEN,
                "out_of_scope",
                "The calling session's access level no longer allows this create.",
            );
        }
    }
    // Registered after the idempotency lock, so a retry waiting on it cannot replace the
    // entry the in-flight create is writing to, and before validation, so a client's
    // long-poll finds it at once.
    let registration = body.idempotency_key.as_deref().map(|key| {
        state.create_progress.register(
            key,
            if local_owner {
                crate::server::create_progress::CreateProgressVisibility::UnixOwnerOnly
            } else {
                crate::server::create_progress::CreateProgressVisibility::WebReadable
            },
        )
    });
    let namespace = state.profile_namespace.read().await;
    let default_profile = state.served_profile().to_string();
    let (mut body, mut resolution_warnings) = match super::cli_create::resolve_cli_creation(
        &state,
        body,
        &default_profile,
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(error) if error.is::<crate::server::session_spawn::SessionBuildPanicked>() => {
            tracing::error!(target: "http.api.sessions", %error, "CLI creation resolution failed");
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Internal server error",
            );
        }
        Err(error)
            if matches!(
                error.downcast_ref(),
                Some(crate::session::builder::BuildRefusal::WorkingDirMissing(_))
            ) =>
        {
            return crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::WorkingDirMissing,
                error.to_string(),
            );
        }
        Err(error) if error.is::<super::cli_create::AgentUnavailable>() => {
            return crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::AgentUnavailable,
                error.to_string(),
            );
        }
        Err(error) if error.is::<super::cli_create::DefaultAgentUnresolved>() => {
            return crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::DefaultAgentUnresolved,
                error.to_string(),
            );
        }
        Err(error) => {
            let code = error
                .downcast_ref::<super::cli_create::CliParentRefused>()
                .map_or("validation_failed", |refused| refused.code());
            return api_error(StatusCode::BAD_REQUEST, code, error.to_string());
        }
    };
    if sandbox_omitted && !state.cityhall_mode {
        let profile = body.profile.clone().unwrap_or(default_profile.clone());
        let path = std::path::PathBuf::from(&body.path);
        body.sandbox = match tokio::task::spawn_blocking(move || {
            super::cli_create::default_sandbox(&profile, &path)
        })
        .await
        .map_err(anyhow::Error::from)
        .flatten()
        {
            Ok(sandbox) => Some(sandbox),
            Err(error) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "validation_failed",
                    error.to_string(),
                )
            }
        };
    }

    if state.cityhall_mode {
        // CityHall derives execution and outbound effects from operator policy.
        if body
            .fork_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
        {
            return (
                StatusCode::FORBIDDEN,
                crate::daemon::ApiErrorCode::CityhallMode.header(),
            )
                .into_response();
        }
        let projects = crate::session::projects::load_merged(&default_profile).unwrap_or_default();
        if projects.is_empty() {
            return api_error(
                StatusCode::BAD_REQUEST,
                "cityhall_no_projects",
                "CityHall mode requires at least one configured project",
            );
        }
        body.scratch = false;
        body.callback_url = None;
        body.command_override = String::new();
        body.extra_args = String::new();
        body.extra_env = Vec::new();
        body.hook_env = Vec::new();
        body.yolo_mode = false;
        body.worktree_enabled = false;
        body.worktree_branch = None;
        body.create_new_branch = false;
        body.base_branch = None;
        body.sandbox = Some(false);
        body.sandbox_image = None;
        body.pull_latest_image = false;
        // Hook approval and skipping setup remain operator-owned.
        body.trust_hooks = None;
        body.trust_review = None;
        body.skip_on_create = false;
        // Registry order selects the primary project.
        let mut paths = projects.into_iter().map(|p| p.path);
        body.path = paths.next().unwrap();
        body.extra_repo_paths = paths.collect();
        body.workspace = false;
        // CityHall owns the view, so the caller cannot leave it unset and have it fall back.
        body.view = Some(crate::session::View::Structured);
        // Fork and import resume an existing agent session and would bypass the
        // server-derived path and ACP gate, so they are not honored here.
        body.fork_from = None;
        body.import_acp_session_id = None;
        let profile = body
            .profile
            .clone()
            .unwrap_or_else(|| default_profile.clone());
        if !agent_is_acp_capable(
            &profile,
            std::path::Path::new(&body.path),
            &body.tool,
            body.agent_name.as_deref(),
        ) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "cityhall_agent_not_acp",
                "CityHall mode requires an ACP-capable agent",
            );
        }
    }
    let _creation_profile = state
        .session_service
        .claim_creation_profile(body.profile.as_deref().unwrap_or(&default_profile));
    drop(namespace);

    // Before the fork source is looked up: opening an unknown profile's store creates it.
    if let Some(resp) = body
        .profile
        .as_deref()
        .and_then(crate::server::api::unknown_profile_response)
    {
        return resp;
    }

    let sandboxed_source = match sandboxed_fork_source(&state, &body).await {
        Ok(source) => source.and_then(|source| {
            let inherited = source.sandbox;
            body.sandbox = Some(true);
            body.sandbox_image = Some(inherited.image).filter(|image| !image.trim().is_empty());
            body.extra_env = inherited.extra_env;
            body.hook_env = inherited.hook_env;
            source.structured
        }),
        Err(response) => return response,
    };
    let sandbox = body.sandbox.unwrap_or_default();

    // Scratch sessions are server-provisioned, so the worktree path is the
    // wrong model. Reject before the builder, for a clear 400 instead of a
    // less-specific bail surfaced as 500.
    if create_body_combines_scratch_and_worktree(&body) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "Cannot combine scratch with worktree mode",
        );
    }
    if body.scratch && !body.extra_repo_paths.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "Cannot combine scratch with extra_repo_paths",
        );
    }
    if body.workspace && !create_body_uses_worktree(&body) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "Workspace mode requires worktree mode",
        );
    }
    // The builder ignores `path` in scratch mode, but accepting both silently
    // can make repo-aware tool validation consult config from a repo the session
    // never uses. Fail loudly.
    if body.scratch && !body.path.trim().is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "Cannot combine scratch with path",
        );
    }

    if !body.hook_env.is_empty() && !sandbox {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "hook_env requires sandbox; host_hooks.before_start only runs for sandboxed sessions",
        );
    }
    if body.pull_latest_image {
        if !sandbox {
            return api_error(
                StatusCode::BAD_REQUEST,
                "validation_failed",
                "pull_latest_image requires sandbox",
            );
        }
        if let Some(refusal) = crate::server::api::create_pull_refusal(
            &state,
            body.sandbox_image.as_deref(),
            body.profile.as_deref(),
        )
        .await
        {
            return refusal;
        }
    }

    // Only the authenticated Unix owner may bypass the shell-metacharacter policy.
    let mut shell_checks: Vec<(&str, &str)> = Vec::new();
    if body.cli.is_some() {
        let args = match shell_words::split(&body.extra_args) {
            Ok(args) => args,
            Err(error) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "validation_failed",
                    error.to_string(),
                )
            }
        };
        if !local_owner {
            for arg in &args {
                if let Err(msg) = super::validate_shell_fields(&[(arg.as_str(), "extra_args")]) {
                    return api_error(StatusCode::BAD_REQUEST, "validation_failed", msg);
                }
            }
        }
        body.extra_args = shell_words::join(args);
    } else {
        shell_checks.push((body.extra_args.as_str(), "extra_args"));
    }
    if !body.scratch && (!local_owner || body.cli.is_none()) {
        shell_checks.push((body.path.as_str(), "path"));
    }
    if let Err(msg) = super::validate_shell_fields(&shell_checks) {
        return api_error(StatusCode::BAD_REQUEST, "validation_failed", msg);
    }
    // #2624: `title`/`group` are display labels, so they go through
    // `validate_display_label` instead. `tool` is checked against the registry,
    // `worktree_branch` is re-sanitized for git-ref safety in the builder, and
    // `profile` is checked against `list_profiles()`. None reaches a shell.
    if let Err(msg) = validate_display_label(&body.group, "group") {
        return api_error(StatusCode::BAD_REQUEST, "validation_failed", msg);
    }
    if let Some(ref title) = body.title {
        if let Err(msg) = validate_display_label(title, "title") {
            return api_error(StatusCode::BAD_REQUEST, "validation_failed", msg);
        }
    }
    if let Some(origin) = body.suggestion.clone() {
        let host = state.plugin_host.clone();
        let published = tokio::task::spawn_blocking(move || {
            let Some(host) = host else {
                return Ok(None);
            };
            let providers = crate::plugin::suggestions::providers();
            host.with_suggestions_db(|conn, profile| {
                let published =
                    crate::plugin::suggestions::is_published(conn, profile, &providers, &origin)?;
                Ok::<_, anyhow::Error>(published.then(|| profile.to_string()))
            })
        })
        .await;
        match published {
            // The session may be created in another profile than the one the
            // suggestion lives in; keep the latter so the link survives.
            Ok(Ok(Some(profile))) => {
                if let Some(origin) = body.suggestion.as_mut() {
                    origin.profile = Some(profile);
                }
            }
            Ok(Ok(None)) => {
                return api_error(
                    StatusCode::CONFLICT,
                    "stale_suggestion",
                    "Suggestion is no longer open; refresh and retry",
                );
            }
            Ok(Err(error)) => {
                return api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    error.to_string(),
                );
            }
            Err(error) => {
                return api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    error.to_string(),
                );
            }
        }
    }

    if let Some(refused) = crate::server::api::refuse_host_launch(sandbox) {
        return refused;
    }
    let validation_profile = body.profile.as_deref().unwrap_or(&default_profile);
    // A fork or import keeps the account its conversation was recorded on.
    let derived = body.fork_from.is_some()
        || body.import_acp_session_id.is_some()
        || body
            .fork_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());
    if !session_tool_identity(
        &body.tool,
        validation_profile,
        std::path::Path::new(&body.path),
    ) {
        // A configured custom agent of that name would have resolved above.
        let registry = crate::plugin::registry();
        if let Some(message) = missing_plugin_message(&registry, &body.tool) {
            return crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::AgentUnavailable,
                message,
            );
        }
        // Create takes only a tool name, so match a held agent by tool alone.
        let message = crate::plugin::agent_integration::remote_held_catalog(
            &registry,
            crate::agents::builtin_tool_names(),
            std::iter::empty(),
        )
        .into_iter()
        .find(|agent| agent.tool == body.tool)
        .map_or_else(
            || format!("Unknown agent '{}'", body.tool),
            |agent| crate::plugin::agent_integration::remote_held_reason(&agent),
        );
        return api_error(StatusCode::BAD_REQUEST, "validation_failed", message);
    }
    // A create that names no view opens in the Agent's configured default view, read
    // from the config the Daemon serves so every client resolves it the same way, while a
    // fork keeps the terminal view an omitted view has always meant.
    //
    // Such a view is a default rather than a request, so the adapter fallback below treats
    // it as a preference.
    let implicit_view = body.view.is_none();
    if body.view.is_none() {
        body.view = Some(resolve_omitted_view(&body, validation_profile).await);
    }
    let account_pinned = body.view == Some(crate::session::View::Structured)
        && pins_account(
            acp_agent_key(&body.tool, body.agent_name.as_deref()),
            validation_profile,
            derived || !body.command_override.trim().is_empty(),
        )
        .await;
    let requested_tool = body.tool.clone();
    if !derived
        && !account_pinned
        && body.view == Some(crate::session::View::Structured)
        && !sandbox
        && body.command_override.trim().is_empty()
        && body.agent_name.as_deref().is_none_or(str::is_empty)
    {
        if let Some(tool) =
            first_free_pool_account(&state, &body.tool, validation_profile, &body.path).await
        {
            body.tool = tool;
        }
    }

    // A structured fork runs the agent that recorded the conversation, so the
    // policy and capability checks below judge that agent.
    if body.view == Some(crate::session::View::Structured) {
        if let Some(parent_id) = fork_from_id(&body) {
            let instances = state.instances.read().await;
            match structured_fork_agent_name(
                &instances,
                parent_id,
                validation_profile,
                &body.tool,
                body.agent_name.as_deref(),
                sandboxed_source
                    .as_ref()
                    .map(|source| source.parent.id.as_str())
                    .or_else(|| body.fork_source_id.as_deref().map(str::trim))
                    .filter(|id| !id.is_empty()),
            ) {
                Ok(agent_name) => body.agent_name = agent_name,
                Err(message) => {
                    return api_error(StatusCode::BAD_REQUEST, "fork_unsupported", message);
                }
            }
        }
    }

    // An import is always structured, and its listing below would launch the adapter.
    let importing = body
        .import_acp_session_id
        .as_deref()
        .is_some_and(|id| !id.is_empty());
    // A defaulted view is a preference, not a request: an Agent whose adapter is missing
    // opens terminal. Judged here, before the policy refusal below, because the policy only
    // governs Sessions that actually run ACP.
    if implicit_view && !importing && body.view == Some(crate::session::View::Structured) {
        if let Some(msg) = missing_structured_adapter(&body, validation_profile).await {
            resolution_warnings.push(format!("{msg}; using terminal view"));
            body.view = Some(crate::session::View::Terminal);
            // The pool order places structured sessions only.
            body.tool = requested_tool;
            // An effort is an ACP setting, and a terminal Session would keep it without
            // ever applying it.
            if body.agent_effort.take().is_some() {
                resolution_warnings.push("the Agent's effort was not applied".to_string());
            }
        }
    }

    // Operator agent allowlist (#3241), answered here rather than failing at
    // spawn. Applies outside CityHall too, whose create path only proves the
    // agent is ACP-capable, not that the operator permits it. Placed after the
    // tool-identity check so an unknown agent reports a 400 about the request
    // rather than a 403 about policy, and gated on the session actually running
    // ACP, since terminal sessions are out of scope.
    if body.view == Some(crate::session::View::Structured) {
        let agent_key = acp_agent_key(&body.tool, body.agent_name.as_deref());
        let profile = validation_profile.to_string();
        let project_path = std::path::PathBuf::from(&body.path);
        let tool = body.tool.clone();
        let agent_name = body.agent_name.clone();
        let acp_capable = tokio::task::spawn_blocking(move || {
            agent_is_acp_capable(&profile, &project_path, &tool, agent_name.as_deref())
        })
        .await
        .unwrap_or(false);
        if acp_capable && !crate::server::api::agent_policy().await.allows(agent_key) {
            return api_error(
                StatusCode::FORBIDDEN,
                "agent_not_allowed",
                crate::acp::supervisor::SupervisorError::AgentNotAllowed(agent_key.to_string())
                    .to_string(),
            );
        }
    }

    // A structured session whose adapter resolves nowhere could only fail to
    // start, so refuse it before anything is provisioned.
    if (body.view == Some(crate::session::View::Structured) && !implicit_view) || importing {
        let missing = missing_structured_adapter(&body, validation_profile).await;
        if let Some(msg) = missing {
            return api_error(StatusCode::BAD_REQUEST, "acp_adapter_missing", msg);
        }
    }

    // A new session has exactly one conversation source.
    if create_body_has_conflicting_sources(&body) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Choose only one import or fork source",
        );
    }

    // A sub-session defaults to its parent's group; an explicit group wins.
    if let Some(parent_id) = body.parent_session_id.as_deref() {
        // The parent must be a live session in the profile this one is created in, as
        // the CLI resolves it; the sidebar links parents by (profile, id). CityHall
        // answers a terminal parent like a missing one, so the mode does not reveal
        // which ids exist.
        let profile = body.profile.as_deref().unwrap_or(&default_profile);
        let parent = state
            .instances
            .read()
            .await
            .iter()
            .find(|i| {
                i.id == parent_id
                    && i.source_profile == profile
                    && !i.is_trashed()
                    && (!state.cityhall_mode || i.is_structured())
            })
            .cloned();
        let Some(parent) = parent else {
            return api_error(
                StatusCode::BAD_REQUEST,
                "parent_not_found",
                format!("No session {parent_id} to be the parent"),
            );
        };
        if parent.is_sandboxed() && !sandbox {
            return api_error(
                StatusCode::BAD_REQUEST,
                "parent_sandboxed",
                format!(
                    "Session {parent_id} is sandboxed, so a session under it must be sandboxed too"
                ),
            );
        }
        if body.group.is_empty() {
            body.group = parent.group_path;
        }
    }

    let worktree_enabled = create_body_uses_worktree(&body);
    let mut import_binding = None;

    // An import resumes one native id in its recorded cwd on the host. AoE
    // enforces the cwd because pi-acp loads at any absolute path, and lists
    // again so the id must still be one the picker could have shown.
    if let Some(import_id) = body
        .import_acp_session_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        let bad = |msg: &str| api_error(StatusCode::BAD_REQUEST, "validation_failed", msg);
        if body
            .agent_name
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty())
        {
            return bad("Importing a session requires a built-in ACP agent");
        }
        if body.scratch || worktree_enabled || !body.extra_repo_paths.is_empty() || sandbox {
            return bad(
                "Importing a session cannot use scratch, a worktree, extra repos, or a sandbox",
            );
        }
        let import_cwd = body.path.trim();
        let listed = match crate::server::api::acp::importable_sessions(
            &state,
            &body.tool,
            validation_profile,
            Some(crate::acp::session_listing::ImportLaunch {
                project: import_cwd.into(),
                command_override: body.command_override.clone(),
            }),
        )
        .await
        {
            Ok(list) => list.sessions,
            Err(e) => return crate::server::api::acp::list_error_response(e),
        };
        let Some(imported) = listed
            .into_iter()
            .find(|session| session.session_id == import_id && session.cwd == import_cwd)
        else {
            return bad("Unknown session for this agent and directory");
        };
        import_binding = imported.conversation_binding;
        body.import_acp_session_id = Some(imported.session_id);
    }

    // Forking an existing session: `fork_from` carries the source session's
    // captured session id. A structured request (`view == Structured`) forks
    // through ACP `session/fork` against the parent's `acp_session_id`; a
    // terminal request resumes the parent agent id with the agent's fork flag.
    // The seed is resolved here, ahead of the build, so an unforkable terminal
    // agent or a missing parent id returns a clean 400 rather than failing
    // later. The builder applies the seed: a structured seed forces the
    // structured view and sets the one-shot `fork_pending`/`import_pending`
    // markers; a terminal seed pre-pins the child id and the Fork intent.
    let mut fork_toggles = crate::session::mcp::mcp_toggle::McpToggles::new();
    let mut fork_workspace = None;
    let structured = body.view == Some(crate::session::View::Structured);
    let mut fork_seed = match fork_from_id(&body)
        // An ACP session id is opaque and reaches the adapter unchanged.
        .map(|id| if structured { id } else { id.trim() })
    {
        Some(parent_id) => {
            // `build_fork_flags` fails closed on an invalid id, which would
            // otherwise start a fresh, non-forked session with no error.
            if !structured && !crate::session::capture::is_valid_session_id(parent_id) {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "fork_invalid",
                    "fork_from is not a valid session id",
                );
            }
            // A structured fork needs a live ACP connection. Reject it here, or
            // the post-build capability check silently downgrades it to a
            // non-forked terminal session, dropping the fork.
            if structured && !request_structured_fork_capable(validation_profile, &body).await {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "fork_unsupported",
                    crate::session::fork::STRUCTURED_FORK_NEEDS_FORKING_AGENT,
                );
            }
            let mut parents = if structured {
                let rows = state.instances.read().await;
                rows.iter()
                    .filter(|row| row.acp_session_id.as_deref() == Some(parent_id))
                    .cloned()
                    .collect()
            } else {
                match stored_fork_parents(&state, validation_profile.to_string()).await {
                    Ok(parents) => parents,
                    Err(response) => return response,
                }
            };
            let picked = body.fork_source_id.as_deref().map(str::trim);
            if let Some(source_id) = picked.filter(|id| structured && !id.is_empty()) {
                parents.retain(|row| row.id == source_id);
                if parents.is_empty() {
                    return structured_fork_source_changed();
                }
            }
            // Only the rows whose conversation the fork reads can describe it.
            match &sandboxed_source {
                // A terminal fork's source is elected below, sandboxed or not.
                _ if !structured => {}
                Some(source) => {
                    parents.retain(|row| source.still_selects(row));
                    if parents.len() != 1 {
                        return structured_fork_source_changed();
                    }
                }
                None if parents.iter().any(|row| !row.is_sandboxed()) => {
                    parents.retain(|row| !row.is_sandboxed())
                }
                None => {}
            }
            if structured && origins_disagree(parent_id, &parents) {
                return api_error(
                    StatusCode::CONFLICT,
                    "fork_source_unavailable",
                    "Sessions with different setups hold that conversation. Send fork_source_id to choose the one to fork.",
                );
            }
            match resolve_create_fork_seed(parent_id, structured, &parents) {
                Ok(seed) => {
                    let inherited = |row: &crate::session::Instance| {
                        (row.mcp_toggles.clone(), row.workspace_info.clone())
                    };
                    (fork_toggles, fork_workspace) = fork_parent(parent_id, structured, &parents)
                        .map(inherited)
                        .unwrap_or_default();
                    Some(seed)
                }
                // The remedy carries the id of the row the refusal is about, so
                // it runs as printed. A refusal naming no row admits no remedy,
                // so the requested id stands in for both.
                Err((denied, index)) => {
                    // The remedy names the profile the parent row lives in,
                    // because `set-session-id` opens only that store.
                    let parent_profile = match index {
                        Some(index) => parents[index].effective_profile(),
                        None => validation_profile.to_string(),
                    };
                    let (title, id) = index.map_or((parent_id, parent_id), |index| {
                        (parents[index].title.as_str(), parents[index].id.as_str())
                    });
                    return api_error(
                        StatusCode::BAD_REQUEST,
                        "fork_unsupported",
                        denied.user_message(title, id, &parent_profile),
                    );
                }
            }
        }
        None => None,
    };

    if let Some(url) = body.callback_url.as_deref() {
        if let Err(msg) = crate::server::callback::validate_callback_url(url) {
            return api_error(StatusCode::BAD_REQUEST, "validation_failed", msg);
        }
    }

    if let Some(source_id) = body
        .fork_session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        fork_seed = match resolve_canonical_fork_seed(&state, &body, source_id).await {
            Ok(seed) => Some(seed),
            Err(response) => return response,
        };
        (fork_toggles, fork_workspace) = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == source_id)
            .map(|row| (row.mcp_toggles.clone(), row.workspace_info.clone()))
            .unwrap_or_default();
    }

    // The source passed under its own profile; the fork launches under this one.
    if sandboxed_source.is_some() {
        let profile = validation_profile.to_string();
        let path = std::path::PathBuf::from(&body.path);
        let (tool, agent_name) = (body.tool.clone(), body.agent_name.clone());
        let refusal = tokio::task::spawn_blocking(move || {
            crate::session::fork::sandbox_fork_refusal_in(
                &profile,
                &path,
                &tool,
                agent_name.as_deref(),
            )
        })
        .await;
        match refusal {
            Ok(None) => {}
            Ok(Some(reason)) => {
                return api_error(StatusCode::BAD_REQUEST, "fork_unsupported", reason);
            }
            Err(error) => {
                tracing::error!(target: "http.api.sessions", %error, "fork check failed");
                return api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "Internal server error",
                );
            }
        }
    }

    if let Some(crate::session::ForkSeed::Structured {
        parent_acp_session_id,
        origin,
        source_id,
        source_store,
    }) = &mut fork_seed
    {
        if let Some(source) = sandboxed_source {
            let id = source.parent.id.clone();
            let _namespace = state.profile_namespace.read().await;
            let lock = state.instance_lock(&id).await;
            let _guard = lock.lock().await;
            if parent_acp_session_id.as_str() != source.origin.session_id.as_str()
                || origin.as_ref() != Some(&source.origin)
                || !state
                    .instances
                    .read()
                    .await
                    .iter()
                    .any(|row| source.still_selects(row))
            {
                return structured_fork_source_changed();
            }
            let verified = tokio::task::spawn_blocking(move || {
                let profile = source.parent.effective_profile();
                let storage = crate::session::Storage::open_unwatched(&profile).ok()?;
                let rows = storage.load().ok()?;
                let row = rows.iter().find(|row| source.still_selects(row))?;
                if crate::session::conversation_carry::fork_source_origin(row).ok()?
                    != source.origin
                {
                    return None;
                }
                Some(source)
            })
            .await;
            let Ok(Some(source)) = verified else {
                return structured_fork_source_changed();
            };
            *source_id = Some(id);
            *source_store = source.origin.store.clone();
            *origin = Some(source.origin);
            (fork_toggles, fork_workspace) =
                (source.parent.mcp_toggles, source.parent.workspace_info);
        } else if sandbox {
            return api_error(
                StatusCode::BAD_REQUEST,
                "fork_unsupported",
                crate::session::fork::SANDBOXED_CHILD_STRUCTURED_FORK,
            );
        }
    }

    let initial_turn = initial_turn.or(body
        .initial_prompt
        .take()
        .map(|text| crate::server::session_spawn::InitialTurn::new(text, body_prompt_origin)));
    let profile = body.profile.unwrap_or(default_profile);
    // `body.profile` is the caller's authority when it names one; otherwise
    // the served profile resolved above, which is also what the validation
    // at `validation_profile` checked against, so the two cannot disagree.
    let progress = registration
        .as_ref()
        .map_or_else(Default::default, |r| Arc::clone(&r.progress));

    let mut spec = crate::server::session_spawn::StructuredSessionSpec {
        title: body.title,
        title_typed: body.title_typed,
        size: body.size,
        path: body.path,
        group: body.group,
        tool: body.tool,
        worktree_enabled,
        worktree_branch: body.worktree_branch,
        create_new_branch: body.create_new_branch,
        base_branch: body.base_branch,
        sandbox,
        sandbox_image: body.sandbox_image,
        pull_latest_image: body.pull_latest_image,
        yolo_mode: body.yolo_mode,
        extra_env: body.extra_env,
        before_start_hook_env: body.hook_env,
        extra_args: body.extra_args,
        command_override: body.command_override,
        extra_repo_paths: body.extra_repo_paths,
        workspace: body.workspace,
        repo_base_branches: body
            .repo_bases
            .into_iter()
            .map(|r| (r.repo, r.base_branch))
            .collect(),
        scratch: body.scratch,
        trust_hooks: body.trust_hooks,
        trust_review: body.trust_review,
        skip_on_create: body.skip_on_create,
        custom_instruction: body.custom_instruction,
        callback_url: body.callback_url,
        idempotency_key: body.idempotency_key.clone(),
        profile,
        // Never decoded from the request body: only the plugin host path
        // stamps these, through create_structured_session (#2897).
        created_by_plugin: None,
        created_from: body_prompt_origin,
        plugin_create_idempotency: None,
        suggestion: body.suggestion,
        pending_initial_turn: initial_turn,
        parent_session_id: body.parent_session_id,
        mcp_access: body.mcp_access,
        cli: body.cli,
        acp_mode_id: None,
        requested_mode_id: None,
        view: body.view.unwrap_or(crate::session::View::Terminal),
        agent_name: body.agent_name,
        agent_model: body.agent_model,
        agent_effort: body.agent_effort,
        account_pinned,
        import_acp_session_id: body.import_acp_session_id,
        import_binding,
        fork_seed,
        mcp_toggles: fork_toggles,
        fork_workspace,
        session_id: None,
        progress: Some(Arc::clone(&progress)),
        requested,
    };

    // A suggestion has one primary Session: claim its link before provisioning
    // anything, and free it again if the create fails.
    if spec.suggestion.is_some() {
        spec.session_id = Some(crate::session::generate_id());
    }
    let wizard = matches!(via, crate::plugin::suggestions::StartedVia::Wizard);
    let link = match claim_suggestion_link(
        &state,
        spec.suggestion.as_ref(),
        spec.session_id.as_deref().unwrap_or_default(),
        via,
        auto_start.as_ref(),
    )
    .await
    {
        Ok(link) => link,
        Err(response) => return response,
    };
    // The Session stores the origin the host resolved, so its source is the item's,
    // not whatever a client put in the request.
    if let (Some((claimed, _, _)), Some(origin)) = (link.as_ref(), spec.suggestion.as_mut()) {
        origin.source_url = claimed.source_url.clone();
    }

    // Detached so a client that drops the connection mid-create (a backgrounded
    // mobile tab) cannot cancel it between persisting and publishing. The guard
    // and registration move with it, so a retry with the same key waits for
    // this create and then finds its session.
    let task_state = Arc::clone(&state);
    let key = body.idempotency_key;
    let task_progress = Arc::clone(&progress);
    let task_reference = reference.to_string();
    let created = tokio::spawn(async move {
        let _idempotency_guard = _idempotency_guard;
        let _registration = registration;
        let _creation_profile = _creation_profile;
        let result = run_create_task(
            async {
                #[cfg(test)]
                panic_hook::fire(key.as_deref()).await;
                task_state
                    .session_service
                    .create_structured_session(spec, None, None)
                    .await
            },
            &task_state.create_progress,
            &task_progress,
            key.as_deref(),
            &task_reference,
        )
        .await;
        // Settled here, not in the handler, so a client that dropped mid-create
        // cannot leave the claim pending.
        settle_suggestion_link(&task_state, link.as_ref(), result.is_ok()).await;
        if let (true, Some((origin, _, _))) = (result.is_ok(), link.as_ref()) {
            record_suggestion_start(&task_state, origin, wizard).await;
        }
        result
    })
    .await
    // Only a runtime shutdown cancels the task; a panic is caught inside it.
    .unwrap_or_else(|e| Err(anyhow::anyhow!("create task did not finish: {e}")));

    match created {
        Ok((outcome, _created)) => {
            let instance = outcome.instance;
            if wait_ready && instance.status == Status::Starting {
                let _ = wait_until_left_starting(&state, &instance.id, WAIT_READY_TIMEOUT).await;
            }
            let mut warnings = outcome.warnings;
            warnings.extend(resolution_warnings);
            created_session_response(&state, &instance.id, warnings, StatusCode::CREATED).await
        }
        Err(e) => {
            // A failed creation can still have committed and rolled back
            // durable state (a borrowed row the rollback released, a profile
            // adopted by a peer). `adopt_committed_profiles` only requests a
            // publish, so without this the cached runtime snapshot can still
            // advertise the phantom row for up to a publish interval after the
            // response is sent. Symmetric with the success arm, which
            // publishes through `created_session_response`.
            if let Err(error) = state.runtime.publish(&state).await {
                tracing::debug!(target: "server.runtime", %error, "publish after failed create failed");
            }
            let failure = create_failure(&e, progress.stage(), reference);
            let failure = match failure {
                Some(failure)
                    if failure.code
                        == crate::daemon::ApiErrorCode::CreateOutcomeUnknown.as_str() =>
                {
                    tracing::warn!(target: "http.api.sessions", error = ?e, "CLI creation outcome unknown");
                    return create_failure_response(failure);
                }
                failure => failure,
            };
            if e.is::<crate::server::session_service::CreationCancelled>() {
                return crate::server::api::api_error_with_code_header(
                    crate::daemon::ApiErrorCode::CreationCancelled,
                    "The creation was cancelled; nothing was provisioned",
                );
            }
            if let Some(required) = sandbox_refusal(&e) {
                return crate::server::api::sandbox_required_response(required);
            }
            if e.is::<CreationTrustChanged>() {
                return crate::server::api::api_error_with_code_header(
                    crate::daemon::ApiErrorCode::CreationTrustChanged,
                    "Repository hook configuration changed; review it again",
                );
            }
            if e.is::<crate::session::NativeStoreUnavailable>()
                || e.is::<crate::session::LaunchFinalizationPending>()
            {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            // A repo whose hooks need approval gets a distinct, structured
            // response so the caller can surface the commands and resubmit with
            // `trust_hooks: true` (#2066), rather than the opaque create_failed.
            if let Some(needs_trust) = e.downcast_ref::<HooksNeedTrust>() {
                return (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({
                        "error": "hooks_need_trust",
                        "message": "Repository hooks require trust. Resubmit with trust_hooks: true to approve.",
                        "on_create": needs_trust.on_create,
                        "on_launch": needs_trust.on_launch,
                        "on_destroy": needs_trust.on_destroy,
                        "needs_mcp_trust": needs_trust.needs_mcp_trust,
                    })),
                )
                    .into_response();
            }
            if let Some(response) = local_create_hook_error_response(&e, local_owner) {
                return response;
            }
            match failure {
                Some(failure) => {
                    create_failure_response(with_local_pull_detail(failure, &e, local_owner))
                }
                None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        }
    }
}

pub(super) fn create_failure_response(
    failure: crate::server::create_progress::CreateFailure,
) -> axum::response::Response {
    let code = [
        crate::daemon::ApiErrorCode::AgentHooksNotApproved,
        crate::daemon::ApiErrorCode::CreateOutcomeUnknown,
        crate::daemon::ApiErrorCode::WorkingDirMissing,
        crate::daemon::ApiErrorCode::BranchNotFound,
    ]
    .into_iter()
    .find(|code| failure.code == code.as_str());
    if let Some(code) = code {
        (code.header(), failure).into_response()
    } else {
        failure.into_response()
    }
}
/// Runs a create inside its detached task. A failure, a panic included, is logged and
/// recorded here, not by the waiting request, which may be gone by now.
pub(super) async fn run_create_task<T>(
    create: impl std::future::Future<Output = anyhow::Result<T>>,
    failures: &crate::server::create_progress::CreateProgressRegistry,
    progress: &crate::server::create_progress::CreateProgress,
    key: Option<&str>,
    reference: &str,
) -> anyhow::Result<T> {
    use futures_util::FutureExt;
    let result = match std::panic::AssertUnwindSafe(create).catch_unwind().await {
        Ok(result) => result,
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            Err(anyhow::Error::new(
                crate::server::session_spawn::SessionBuildPanicked(message.to_owned()),
            ))
        }
    };
    if let Err(e) = &result {
        let stage = progress.stage();
        if let Some(failure) = create_failure(e, stage, reference) {
            log_create_failure(e, stage, reference);
            if let Some(key) = key.filter(|_| !lost_shared_pull(e)) {
                failures.record_failure(key, failure);
            }
        }
    }
    result
}

/// A create whose image pull was cancelled for everyone provisioned nothing, so a same-key
/// retry may run again once the image can be pulled.
fn lost_shared_pull(e: &anyhow::Error) -> bool {
    use crate::containers::error::DockerError;
    create_cause(e).0.chain().any(|cause| {
        cause
            .downcast_ref::<crate::server::session_spawn::ImageUpdateFailed>()
            .is_some_and(|failed| {
                failed.failure == crate::server::session_spawn::UpdateFailure::Cancelled
            })
            || matches!(
                cause.downcast_ref::<DockerError>(),
                Some(DockerError::PullCancelled(_))
            )
    })
}

pub(super) fn log_create_failure(
    e: &anyhow::Error,
    stage: crate::server::create_progress::CreateStage,
    reference: &str,
) {
    if let Some(panicked) = e.downcast_ref::<crate::server::session_spawn::SessionBuildPanicked>() {
        tracing::error!(target: "http.api.sessions", %reference, ?stage, "Session creation panicked: {}", panicked.0);
    } else {
        tracing::warn!(target: "http.api.sessions", %reference, ?stage, "Session creation failed: {:#}", e);
    }
}

fn sandbox_refusal(e: &anyhow::Error) -> Option<&crate::session::config::SandboxRequired> {
    e.chain().find_map(|cause| cause.downcast_ref())
}

/// The response for a failed create; `None` for a refusal the caller corrects and
/// resubmits with the same key.
pub(super) fn create_failure(
    e: &anyhow::Error,
    stage: crate::server::create_progress::CreateStage,
    reference: &str,
) -> Option<crate::server::create_progress::CreateFailure> {
    use crate::server::create_progress::CreateFailure;
    if e.is::<crate::server::session_spawn::CliCreationOutcomeUnknown>() {
        let code = crate::daemon::ApiErrorCode::CreateOutcomeUnknown;
        return Some(CreateFailure::new(
            code.status(),
            code.as_str(),
            "Creation finalization was not confirmed. Check the Daemon session state before creating again.",
            stage,
            reference,
        ));
    }
    if let Some(refusal) = e.downcast_ref::<crate::session::HostHookApprovalRequired>() {
        let code = crate::daemon::ApiErrorCode::AgentHooksNotApproved;
        return Some(CreateFailure::new(
            code.status(),
            code.as_str(),
            &refusal.to_string(),
            stage,
            reference,
        ));
    }
    if let Some(
        refusal @ crate::session::builder::structured::StructuredChoiceError::AdapterMissing(_),
    ) = e.downcast_ref::<crate::session::builder::structured::StructuredChoiceError>()
    {
        return Some(CreateFailure::new(
            StatusCode::BAD_REQUEST,
            "acp_adapter_missing",
            &refusal.to_string(),
            stage,
            reference,
        ));
    }
    // A refusal the caller corrects and resends under the same idempotency key must not
    // be frozen into the replay map: recording it would make every later attempt on that
    // key short-circuit on the first refusal for a whole FAILURE_TTL. `HooksNeedTrust` is
    // the same contract, and so is each refusal this branch added.
    if e.downcast_ref::<HooksNeedTrust>().is_some()
        || e.downcast_ref::<CreationTrustChanged>().is_some()
        || sandbox_refusal(e).is_some()
        || e.downcast_ref::<crate::server::session_service::CreationCancelled>()
            .is_some()
        || e.downcast_ref::<crate::session::NativeStoreUnavailable>()
            .is_some()
        || e.downcast_ref::<crate::session::LaunchFinalizationPending>()
            .is_some()
    {
        return None;
    }
    // A build-task panic keeps its 500; a plain build failure is a 400.
    let (status, code, message) = if e
        .downcast_ref::<crate::server::session_spawn::SessionBuildPanicked>()
        .is_some()
    {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Internal server error".to_string(),
        )
    } else {
        let (code, message) = public_create_session_error(e);
        (StatusCode::BAD_REQUEST, code, message)
    };
    Some(CreateFailure::new(status, code, &message, stage, reference))
}

/// `GET /api/sessions/create-progress/{key}`: stage and hook output of an
/// in-flight create sent with this `idempotency_key`. 404 when none is running,
/// or `409 create_outcome_unknown` when its row is still `Creating` with no
/// create behind it, as a Daemon restart leaves it.
/// `?wait=session_id` holds the answer until the create names its Session or ends.
pub async fn create_session_progress(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    axum::extract::Query(query): axum::extract::Query<CreateSessionQuery>,
    local: Option<axum::Extension<crate::server::principal::Principal>>,
) -> impl IntoResponse {
    let snapshot = if query.wait.as_deref() == Some("session_id") {
        state
            .create_progress
            .snapshot_once_named(&key, local.as_deref(), WAIT_READY_TIMEOUT)
            .await
    } else {
        state.create_progress.snapshot(&key, local.as_deref())
    };
    if let Some(snapshot) = snapshot {
        return Json(snapshot).into_response();
    }
    // A create registers before it adds its row and drops the registration only after the row
    // leaves Creating, so: Creating, then unregistered, then still Creating is an orphan.
    // CityHall hides terminal rows, so it can't tell their orphans apart either.
    let creating = || async {
        find_by_idempotency_key(&state.instances.read().await, &key).is_some_and(|row| {
            row.status == Status::Creating && (!state.cityhall_mode || row.is_structured())
        })
    };
    if creating().await && !state.create_progress.is_registered(&key) && creating().await {
        return crate::server::api::api_error_with_code_header(
            crate::daemon::ApiErrorCode::CreateOutcomeUnknown,
            "This session's creation did not finish, so whether it was created is unknown.",
        );
    }
    bare_not_found()
}

/// A local owner also sees why a requested image pull failed; the replayed failure stays public.
pub(super) fn with_local_pull_detail(
    failure: crate::server::create_progress::CreateFailure,
    error: &anyhow::Error,
    local_owner: bool,
) -> crate::server::create_progress::CreateFailure {
    let detail = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::server::session_spawn::ImageUpdateFailed>())
        .map(|failed| failed.detail.as_str())
        .filter(|detail| local_owner && !detail.is_empty());
    match detail {
        Some(detail) => crate::server::create_progress::CreateFailure::new(
            failure.status,
            failure.code,
            &format!("{} {detail}", failure.message),
            failure.stage,
            &failure.reference,
        ),
        None => failure,
    }
}

pub(super) fn local_create_hook_error_response(
    error: &anyhow::Error,
    local_owner: bool,
) -> Option<axum::response::Response> {
    if !local_owner {
        return None;
    }
    let hook_failed = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<CreateHookFailed>())?;
    Some(
        (
            StatusCode::BAD_REQUEST,
            crate::daemon::ApiErrorCode::CreateHookFailed.header(),
            hook_failed.to_string(),
        )
            .into_response(),
    )
}

async fn created_session_response(
    state: &Arc<AppState>,
    id: &str,
    warnings: Vec<String>,
    status: StatusCode,
) -> axum::response::Response {
    let snapshot = match state.runtime.publish(state).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let Some(row) = snapshot
        .value
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
    else {
        return crate::server::api::session_gone_after_persist();
    };
    let mut response = std::borrow::Cow::Borrowed(row);
    if !warnings.is_empty() {
        response.to_mut().warnings = warnings;
    }
    crate::server::runtime::mutation_response(&snapshot.value.cursor, (status, Json(response)))
}

/// What a create failed on, seen through a failed on_create hook, which keeps its cause as a
/// field, not a source, so `chain()` alone doesn't reach it. Container setup, and with it a
/// missing image's pull, runs inside the hooks.
fn create_cause(e: &anyhow::Error) -> (&anyhow::Error, Option<&CreateHookFailed>) {
    let hook = e
        .chain()
        .find_map(|cause| cause.downcast_ref::<CreateHookFailed>());
    (hook.map_or(e, |hook| &hook.cause), hook)
}

/// Expose typed creation failures without leaking raw output or internal paths.
pub(super) fn public_create_session_error(e: &anyhow::Error) -> (&'static str, String) {
    if let Some(duplicate) = e.downcast_ref::<crate::server::session_spawn::CliDuplicateSession>() {
        return ("create_failed", duplicate.to_string());
    }
    if let Some(refused) = e
        .chain()
        .find_map(|cause| cause.downcast_ref::<super::cli_create::CliParentRefused>())
    {
        return (refused.code(), refused.to_string());
    }
    if let Some(mismatch) = e
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::session::fork::ForkAgentMismatch>())
    {
        return ("fork_unsupported", mismatch.to_string());
    }
    if let Some(refused) = e
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::session::fork::ForkIntoSandboxUnsupported>())
    {
        return ("fork_unsupported", refused.to_string());
    }
    if let Some(refused) = e.downcast_ref::<crate::session::fork::ForkHostSourceIntoSandbox>() {
        return ("fork_unsupported", refused.to_string());
    }
    if let Some(refused) = e.downcast_ref::<crate::session::fork::ForkUnrecordedSourceIntoSandbox>()
    {
        return ("fork_unsupported", refused.to_string());
    }
    if let Some(refused) = e.downcast_ref::<crate::session::conversation_carry::ForkCopyRefusal>() {
        return ("fork_unsupported", refused.not_created());
    }
    use crate::containers::error::DockerError;
    use crate::session::builder::BuildRefusal;
    use crate::session::config::repo_config::HookFailed;

    let (e, create_hook) = create_cause(e);
    let from_repo = create_hook.is_some_and(|hook| hook.from_repo);
    let runtime = || crate::containers::get_container_runtime().display_name();
    let unavailable = |why: String| ("sandbox_unavailable", why);
    for cause in e.chain() {
        if let Some(hook) = cause.downcast_ref::<HookFailed>() {
            let ended = match hook.exit_code {
                Some(code) => format!("exited with code {code}"),
                None => "was stopped before it exited".to_string(),
            };
            // Repo approval covers only the repo's commands; global and profile ones stay unnamed.
            let message = if from_repo {
                format!("The Repo hook `{}` {ended}.", hook.command)
            } else {
                format!("An on_create hook {ended}.")
            };
            return ("hook_failed", message);
        }
        if let Some(refusal) = cause.downcast_ref::<BuildRefusal>() {
            return match refusal {
                BuildRefusal::RuntimeNotInstalled => unavailable(not_installed(runtime())),
                BuildRefusal::RuntimeNotRunning => unavailable(not_running(runtime())),
                BuildRefusal::WorkingDirMissing(_) => (
                    "working_dir_missing",
                    "The Working directory doesn't exist where the Daemon runs.".to_string(),
                ),
            };
        }
        if let Some(failed) =
            cause.downcast_ref::<crate::server::session_spawn::ImageUpdateFailed>()
        {
            // The banner's wording for the same pull failure; the runtime's output is added for local owners.
            let message = match failed.failure {
                crate::server::session_spawn::UpdateFailure::Cancelled => format!(
                    "Couldn't pull the latest Sandbox image {}: {}.",
                    failed.image,
                    crate::server::session_spawn::CANCELLED_UPDATE
                ),
                crate::server::session_spawn::UpdateFailure::Pull(reason) => reason.user_text(),
            };
            return ("sandbox_image_update_failed", message);
        }
        if let Some(both) =
            cause.downcast_ref::<crate::containers::sandbox_image::AutomaticImagesUnavailable>()
        {
            return (
                "sandbox_image_pull_failed",
                format!(
                    "Couldn't pull the Sandbox image {} or its minor tag {}.",
                    both.exact, both.minor
                ),
            );
        }
        match cause.downcast_ref::<DockerError>() {
            Some(DockerError::NotInstalled) => return unavailable(not_installed(runtime())),
            Some(DockerError::DaemonNotRunning) => return unavailable(not_running(runtime())),
            Some(DockerError::PermissionDenied) => {
                return unavailable(format!(
                    "The Daemon's user isn't allowed to use {}, so the Sandbox can't start.",
                    runtime()
                ))
            }
            Some(DockerError::ImagePullFailed { image, .. }) => {
                return (
                    "sandbox_image_pull_failed",
                    format!("Couldn't pull the Sandbox image {image}."),
                )
            }
            // A missing image's pull, cancelled for everyone while this create waited on it.
            Some(DockerError::PullCancelled(image)) => {
                return (
                    "sandbox_image_pull_failed",
                    format!("Couldn't pull the Sandbox image {image}: the pull was cancelled."),
                )
            }
            _ => {}
        }
    }
    if let Some(git_err) = e.chain().find_map(|c| c.downcast_ref::<GitError>()) {
        match git_err {
            GitError::BranchNotFound(_) => return ("branch_not_found", git_err.to_string()),
            GitError::WorktreeAlreadyExists(_)
            | GitError::BranchAlreadyCheckedOut(_)
            | GitError::InvalidTemplate(_)
            | GitError::NotAGitRepo => return ("create_failed", git_err.to_string()),
            // Raw command output / libgit2 / IO: not safe to expose.
            GitError::WorktreeCommandFailed(_)
            | GitError::CloneFailed(_)
            | GitError::WorktreeNotFound(_)
            | GitError::Git2Error(_)
            | GitError::IoError(_) => {}
        }
    }
    ("create_failed", "Failed to create session".to_string())
}

fn not_installed(runtime: &str) -> String {
    format!("{runtime} isn't installed where the Daemon runs, so the Sandbox can't start.")
}

fn not_running(runtime: &str) -> String {
    format!("{runtime} isn't running, so the Sandbox can't start. Start {runtime}, then try again.")
}

/// Lets a test make the create with one idempotency key panic once released.
#[cfg(test)]
pub(super) mod panic_hook {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::Notify;

    #[derive(Default)]
    pub(in crate::server::api::sessions) struct Gate {
        entered: Notify,
        release: Notify,
    }

    impl Gate {
        /// Returns once the detached create is parked here, so a test that aborts the
        /// request afterwards cannot cancel the create before it owns its claim.
        pub(in crate::server::api::sessions) async fn wait_until_entered(&self) {
            tokio::time::timeout(Duration::from_secs(30), self.entered.notified())
                .await
                .expect("detached create did not reach the panic gate");
        }

        pub(in crate::server::api::sessions) fn release(&self) {
            self.release.notify_one();
        }
    }

    static GATE: Mutex<Option<(String, Arc<Gate>)>> = Mutex::new(None);

    pub(in crate::server::api::sessions) fn arm(key: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        *GATE.lock().unwrap() = Some((key.to_owned(), Arc::clone(&gate)));
        gate
    }

    pub(super) async fn fire(key: Option<&str>) {
        let armed = {
            let mut gate = GATE.lock().unwrap();
            match gate.as_ref() {
                Some((armed, _)) if Some(armed.as_str()) == key => {
                    gate.take().map(|(_, gate)| gate)
                }
                _ => None,
            }
        };
        if let Some(gate) = armed {
            gate.entered.notify_one();
            gate.release.notified().await;
            panic!("create panic injected by test");
        }
    }
}
