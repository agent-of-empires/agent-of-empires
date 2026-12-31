//! Rebuilding structured session rows from the live worker registry when
//! the stored rows disagree with it.

use crate::session::Instance;
use std::sync::Arc;

use super::state::AppState;

pub(super) struct StructuredRowRepair {
    session_id: String,
    source_profile: String,
    agent_name: Option<String>,
    agent_model: Option<String>,
    acp_session_id: String,
}

pub(super) type LiveStructuredWorkerRecord =
    (crate::process::worker_registry::WorkerRecord, String);

fn registry_can_restore(row: &Instance, selected: &str) -> bool {
    if row.is_structured() || row.acp_establishment.is_some() || row.fork_pending.is_some() {
        return false;
    }
    match &row.resume_intent {
        crate::session::ResumeIntent::Default => row
            .acp_session_id
            .as_deref()
            .is_none_or(|id| id == selected),
        crate::session::ResumeIntent::Use(id) => id == selected,
        _ => false,
    }
}

pub(super) fn live_structured_worker_records() -> Vec<LiveStructuredWorkerRecord> {
    use crate::process::worker_registry::{self, is_record_live};

    let records = match worker_registry::list() {
        Ok(records) => records,
        Err(e) => {
            tracing::warn!(
                target: "server.file_watch",
                error = %e,
                "worker registry list failed; structured row repair disabled this tick"
            );
            return Vec::new();
        }
    };
    records
        .into_iter()
        .filter(is_record_live)
        .filter_map(|record| {
            let acp_session_id = record
                .stored_acp_session_id
                .as_deref()
                .filter(|id| !id.is_empty())?
                .to_string();
            Some((record, acp_session_id))
        })
        .collect()
}

/// Runs before the ACP overlay so freshly repaired rows pass the
/// `is_structured()` gate and keep their live worker status.
pub(super) fn repair_structured_rows_from_live_workers(
    merged: &mut [Instance],
    records: Vec<LiveStructuredWorkerRecord>,
) -> Vec<StructuredRowRepair> {
    let live_by_id: std::collections::HashMap<String, LiveStructuredWorkerRecord> = records
        .into_iter()
        .map(|(record, acp_session_id)| (record.session_id.clone(), (record, acp_session_id)))
        .collect();

    let mut repairs = Vec::new();
    for inst in merged.iter_mut() {
        let Some((record, acp_session_id)) = live_by_id.get(&inst.id) else {
            continue;
        };
        if !registry_can_restore(inst, acp_session_id) {
            continue;
        }
        inst.runtime = crate::session::View::Structured;
        if inst.agent_name.is_none() && !record.agent_key.is_empty() {
            inst.agent_name = Some(record.agent_key.clone());
        }
        if inst.agent_model.is_none() {
            inst.agent_model = record.model.clone();
        }
        inst.acp_session_id = Some(acp_session_id.clone());
        inst.acp_load_session_capable = None;
        tracing::warn!(
            target: "server.file_watch",
            session = %inst.id,
            pid = record.pid,
            "repaired structured session row from live ACP worker registry"
        );
        repairs.push(StructuredRowRepair {
            session_id: inst.id.clone(),
            source_profile: inst.source_profile.clone(),
            agent_name: inst.agent_name.clone(),
            agent_model: inst.agent_model.clone(),
            acp_session_id: acp_session_id.clone(),
        });
    }
    repairs
}

pub(super) async fn persist_structured_row_repairs(
    state: &Arc<AppState>,
    repairs: Vec<StructuredRowRepair>,
    fresh: &mut Vec<Instance>,
    metadata: &mut super::reload::CanonicalMetadata,
    transition: &Arc<crate::session::StorageTransition>,
    _publication: &tokio::sync::RwLockWriteGuard<'_, ()>,
) -> Result<(), super::reload::ReloadFailure> {
    let mut by_profile: std::collections::HashMap<String, Vec<StructuredRowRepair>> =
        std::collections::HashMap::new();
    for repair in repairs {
        by_profile
            .entry(repair.source_profile.clone())
            .or_default()
            .push(repair);
    }
    for (profile, repairs) in by_profile {
        let file_watch = state.file_watch.clone();
        let storage_profile = profile.clone();
        let transition = transition.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let storage = crate::session::Storage::open(&storage_profile, file_watch)?;
            transition.update_with_snapshot(&storage, |all, _groups| {
                for repair in repairs {
                    let inst = all
                        .iter_mut()
                        .find(|i| i.id == repair.session_id)
                        .ok_or_else(|| anyhow::anyhow!("structured repair target disappeared"))?;
                    anyhow::ensure!(
                        registry_can_restore(inst, &repair.acp_session_id),
                        "structured repair target changed"
                    );
                    inst.runtime = crate::session::View::Structured;
                    if inst.agent_name.is_none() {
                        inst.agent_name = repair.agent_name;
                    }
                    if inst.agent_model.is_none() {
                        inst.agent_model = repair.agent_model;
                    }
                    inst.acp_session_id = Some(repair.acp_session_id);
                }
                Ok(())
            })
        })
        .await;
        let error = match saved {
            Ok(Ok(((), rows, groups))) => {
                super::reload::replace_committed_profiles(
                    fresh,
                    metadata,
                    [(&profile, rows, groups)],
                    |_| None,
                )?;
                continue;
            }
            Ok(Err(error)) => error,
            Err(error) => error.into(),
        };
        return Err(super::reload::ReloadFailure {
            health: crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::ProfileData,
                profiles: vec![profile],
            },
            source: error,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn repair_structured_rows_from_live_workers_restores_structured_session_rows() {
        let temp = tempfile::TempDir::with_prefix_in("aoe-repair-", "/tmp").expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());

        // A live worker registry record per session id, with the model and ACP session
        // id the repair reads back.
        let save_worker = |id: &str, model: Option<&str>, acp_session_id: Option<&str>| {
            let socket_path = crate::process::worker_registry::workers_dir()
                .expect("workers dir")
                .join(format!("{id}.sock"));
            crate::process::worker_registry::touch_live_socket(&socket_path);
            let record = crate::process::worker_registry::WorkerRecord::new(
                id.to_string(),
                std::process::id(),
                socket_path,
                "codex-acp".to_string(),
                "codex".to_string(),
                std::path::PathBuf::from("/tmp/repo"),
                model.map(str::to_string),
                Vec::new(),
                Vec::new(),
                acp_session_id.map(str::to_string),
                Some("default".to_string()),
            );
            crate::process::worker_registry::save(&record).expect("save worker record");
        };
        save_worker("repair-live", Some("gpt-5"), Some("acp-session-1"));
        save_worker("repair-existing", Some("gpt-5"), Some("acp-session-2"));
        save_worker("repair-no-id", None, None);
        save_worker("repair-empty-id", None, Some(""));

        let mut rows = vec![
            Instance::new("repair-live", "/tmp/repo"),
            Instance::new("repair-existing", "/tmp/repo"),
            Instance::new("repair-no-id", "/tmp/repo"),
            Instance::new("repair-empty-id", "/tmp/repo"),
        ];
        rows[0].id = "repair-live".to_string();
        rows[0].acp_load_session_capable = Some(true);
        rows[1].id = "repair-existing".to_string();
        rows[1].agent_name = Some("custom-agent".to_string());
        rows[1].agent_model = Some("custom-model".to_string());
        rows[2].id = "repair-no-id".to_string();
        rows[3].id = "repair-empty-id".to_string();

        let mut pinned = Instance::new("pinned", "/tmp/repo");
        pinned.id = "repair-live".into();
        pinned.resume_intent = crate::session::ResumeIntent::Use("selected".into());
        let refused = repair_structured_rows_from_live_workers(
            std::slice::from_mut(&mut pinned),
            live_structured_worker_records(),
        );
        assert!(refused.is_empty());
        assert_eq!(pinned.runtime, crate::session::View::Terminal);
        assert_eq!(pinned.acp_session_id, None);

        let live_records = live_structured_worker_records();
        let repairs = repair_structured_rows_from_live_workers(&mut rows, live_records);

        assert_eq!(repairs.len(), 2);
        assert_eq!(repairs[0].session_id, "repair-live");
        assert_eq!(repairs[0].acp_session_id, "acp-session-1");
        assert_eq!(rows[0].runtime, crate::session::View::Structured);
        assert_eq!(rows[0].agent_name.as_deref(), Some("codex"));
        assert_eq!(rows[0].agent_model.as_deref(), Some("gpt-5"));
        assert_eq!(rows[0].acp_session_id.as_deref(), Some("acp-session-1"));
        assert_eq!(rows[0].acp_load_session_capable, None);
        assert_eq!(rows[1].runtime, crate::session::View::Structured);
        assert_eq!(rows[1].agent_name.as_deref(), Some("custom-agent"));
        assert_eq!(rows[1].agent_model.as_deref(), Some("custom-model"));
        assert_eq!(rows[1].acp_session_id.as_deref(), Some("acp-session-2"));
        assert_eq!(rows[2].runtime, crate::session::View::Terminal);
        assert_eq!(rows[2].acp_session_id, None);
        assert_eq!(rows[3].runtime, crate::session::View::Terminal);
        assert_eq!(rows[3].acp_session_id, None);
    }
}
