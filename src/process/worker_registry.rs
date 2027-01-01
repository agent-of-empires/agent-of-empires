//! On-disk registry of detached ACP workers at `<app_dir>/acp-workers/<session_id>.json` (mode 0600).
//! Writes and owned deletes serialize on a per-session lock so a superseded runner cannot
//! unlink its replacement's record.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::util::now_secs;

pub use crate::process::worker::{is_pid_alive, validate_id as validate_session_id};

/// Generation 7 binds runner retirement to a kernel birth identity.
pub const RUNNER_VERSION: u32 = 7;
const LEGACY_CONTROL_V5: u32 = 5;

/// Proof for retiring this exact legacy runner, never for attaching or sending ACP requests.
pub struct AttestedV5Runner(WorkerRecord);

impl AttestedV5Runner {
    pub fn record(&self) -> &WorkerRecord {
        &self.0
    }

    pub async fn observe(record: WorkerRecord) -> Result<Self> {
        use crate::acp::control_protocol::{self, ControlBody};
        anyhow::ensure!(
            record.runner_version == RUNNER_VERSION
                && record
                    .control_protocol_version
                    .is_none_or(|version| version == LEGACY_CONTROL_V5)
                && record.runner_identity.is_some()
                && record.prime_runtime.is_none()
                && record.agent_key != "prime-agent",
            "legacy runner does not qualify for automatic retirement"
        );
        let expected = record
            .runner_identity
            .as_ref()
            .expect("checked birth identity");
        let socket = expected_socket(&record);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            let mut connection = tokio::net::UnixStream::connect(socket).await?;
            anyhow::ensure!(
                crate::process::worker::connected_peer_pid(&connection) == Some(record.pid)
                    && crate::process::process_birth_identity(record.pid)?.as_ref()
                        == Some(expected),
                "legacy socket does not belong to the recorded runner"
            );
            anyhow::ensure!(
                matches!(control_protocol::read_frame(&mut connection).await?,
                    Some(ControlBody::Hello {
                        control_protocol_version: LEGACY_CONTROL_V5,
                        session_id, prompt_head: None, native_autonomous: None,
                    }) if session_id == record.session_id),
                "legacy runner did not send the matching v5 Hello"
            );
            anyhow::ensure!(
                crate::process::process_birth_identity(record.pid)?.as_ref() == Some(expected),
                "legacy runner changed while observing Hello"
            );
            // Never send Attach. The old runner keeps its current connection and replay queue.
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(Self(record))
    }
}

/// Frozen scope authority for this runner, never a session-wide wildcard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ScopeOwnership {
    Unscoped,
    Owned { unit: String },
    Unresolved,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerRecord {
    pub runner_version: u32,
    /// Missing/null means unknown. Only an actual runner publication claims a
    /// control protocol; generic records must not invent legacy capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_protocol_version: Option<u32>,
    /// Build identity of the runner that wrote the record; independent of `runner_version`.
    /// Legacy records default to "", which forces a one-time respawn.
    #[serde(default)]
    pub build_version: String,
    pub session_id: String,
    pub pid: u32,
    #[serde(default)]
    pub runner_identity: Option<crate::process::ProcessBirthIdentity>,
    pub socket_path: PathBuf,
    /// Not the registry key; use `agent_key` to resolve a profile.
    pub agent_name: String,
    #[serde(default)]
    pub agent_key: String,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub additional_dirs: Vec<PathBuf>,
    pub provider_env_keys: Vec<String>,
    pub stored_acp_session_id: Option<String>,
    #[serde(default)]
    pub source_profile: Option<String>,
    #[serde(default)]
    pub prime_runtime: Option<crate::process::prime::PrimeRuntime>,
    /// Together with `pid`, identifies the exact runner process. Older records default to 0.
    #[serde(default)]
    pub generation: u64,
    /// The plugin proxy the runner launched ahead of the adapter, if any.
    #[serde(default)]
    pub proxy: Option<crate::acp::acp_client::ProxySpec>,
    /// Display name of the proxy a `neutral_boot` fallback dropped; the adapter runs raw.
    #[serde(default)]
    pub degraded: Option<String>,
    /// The compat the adapter was launched under, which a reattach judges it by again.
    #[serde(default)]
    pub adapter_compat: Option<crate::acp::agent_compat::DeclaredCompat>,
    /// The execution the daemon pinned for this runner, which a reattach restores. Older
    /// records and a daemon that died before writing it leave it unset.
    #[serde(default)]
    pub execution: Option<crate::acp::agent_profiles::Execution>,
    /// What the session had before the switch that started this runner.
    #[serde(default)]
    pub switched_from: Option<SwitchedFrom>,
    pub scope: ScopeOwnership,
    pub started_at: u64,
    pub last_attached_at: Option<u64>,
    pub detached_at: Option<u64>,
}

/// The agent and provider a session's row names until a switch is saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchedFrom {
    agent: Option<String>,
    provider: Option<String>,
}

impl SwitchedFrom {
    pub fn of(row: &crate::session::Instance) -> Self {
        Self {
            agent: row.agent_name.clone(),
            provider: row.agent_provider.clone(),
        }
    }
}

/// Non-destructive admission refusal, independent of native process liveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlRefusalReason {
    ProtocolUnknown,
    ProtocolIncompatible,
    OwnershipUnconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlAdmissionRefusal {
    pub reason: ControlRefusalReason,
    pub owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    pub declared_protocol: Option<u32>,
    pub observed_protocol: Option<u32>,
    pub route_fingerprint: Option<[u8; 32]>,
}

impl ControlAdmissionRefusal {
    pub fn from_record(record: &WorkerRecord, reason: ControlRefusalReason) -> Self {
        Self {
            reason,
            owner: Some(crate::acp::runner_lifecycle::RunnerIdentity::from_record(
                record,
            )),
            declared_protocol: record.control_protocol_version,
            observed_protocol: None,
            route_fingerprint: Some(control_route_fingerprint(&expected_socket(record))),
        }
    }

    pub fn unconfirmed(owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>) -> Self {
        Self {
            reason: ControlRefusalReason::OwnershipUnconfirmed,
            owner,
            declared_protocol: None,
            observed_protocol: None,
            route_fingerprint: None,
        }
    }
}

impl ControlAdmissionRefusal {
    pub fn observation(self) -> crate::acp::state::AcpConnectionUnavailability {
        use crate::acp::state::{AcpConnectionCause, AcpConnectionPhase, AcpConnectionSource};
        crate::acp::state::AcpConnectionUnavailability {
            source: AcpConnectionSource::RunnerRecord,
            cause: match self.reason {
                ControlRefusalReason::ProtocolUnknown => AcpConnectionCause::ControlProtocolUnknown,
                ControlRefusalReason::ProtocolIncompatible => {
                    AcpConnectionCause::ControlProtocolIncompatible
                }
                ControlRefusalReason::OwnershipUnconfirmed => {
                    AcpConnectionCause::OwnershipUnconfirmed
                }
            },
            phase: AcpConnectionPhase::Establishing,
        }
    }
}

impl std::fmt::Display for ControlAdmissionRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .write_str("We could not reconnect to the agent. Restart the session to try again.")
    }
}

/// Metadata is a prerequisite to dialing, never proof of native usability.
pub fn control_protocol_refusal(record: &WorkerRecord) -> Option<ControlAdmissionRefusal> {
    let reason = match record.control_protocol_version {
        None => ControlRefusalReason::ProtocolUnknown,
        Some(version) if version != crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION => {
            ControlRefusalReason::ProtocolIncompatible
        }
        Some(_) if record.runner_identity.is_none() => ControlRefusalReason::OwnershipUnconfirmed,
        Some(_) => return None,
    };
    Some(ControlAdmissionRefusal::from_record(record, reason))
}

/// An unavailable socket is not evidence that its recorded process died.
/// An unreaped process has exited and cannot serve a retained control channel.
pub fn retained_process_may_be_alive(record: &WorkerRecord) -> bool {
    let executing =
        crate::process::process_executing(record.pid).unwrap_or_else(|_| is_pid_alive(record.pid));
    if !executing {
        return false;
    }
    match (
        record.runner_identity.as_ref(),
        crate::process::process_birth_identity(record.pid),
    ) {
        (Some(expected), Ok(Some(current))) => expected == &current,
        _ => true,
    }
}

/// Refuse unknown live ownership before reconciliation or replacement side effects.
pub fn control_admission(
    session_id: &str,
) -> std::result::Result<Option<WorkerRecord>, ControlAdmissionRefusal> {
    let guard = try_registry_lock(session_id)
        .map_err(|_| ControlAdmissionRefusal::unconfirmed(None))?
        .ok_or_else(|| ControlAdmissionRefusal::unconfirmed(None))?;
    guard.control_admission()
}

fn control_admission_for_record(
    session_id: &str,
    record: Option<WorkerRecord>,
) -> std::result::Result<Option<WorkerRecord>, ControlAdmissionRefusal> {
    let record = match record {
        Some(record) if retained_process_may_be_alive(&record) => {
            if let Some(refusal) = control_protocol_refusal(&record) {
                return Err(refusal);
            }
            return match socket_exists(&expected_socket(&record)) {
                true => Ok(Some(record)),
                false => Err(ControlAdmissionRefusal::from_record(
                    &record,
                    ControlRefusalReason::OwnershipUnconfirmed,
                )),
            };
        }
        record => record,
    };
    let socket = match record.as_ref() {
        Some(record) => expected_socket(record),
        None => socket_path_for(session_id)
            .map(|path| crate::process::worker::control_socket_sibling(&path))
            .map_err(|_| ControlAdmissionRefusal::unconfirmed(None))?,
    };
    match crate::process::worker::observe_socket_peer(&socket) {
        Ok(None) => Ok(record),
        Ok(Some(_)) | Err(_) => {
            Err(ControlAdmissionRefusal::unconfirmed(record.as_ref().map(
                crate::acp::runner_lifecycle::RunnerIdentity::from_record,
            )))
        }
    }
}

pub(crate) fn control_route_fingerprint(path: &Path) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(path.as_os_str().as_encoded_bytes()).into()
}

/// A refusal is conditional on its original owner and declaration, not a worker epoch.
pub fn refusal_still_applies(session_id: &str, refusal: &ControlAdmissionRefusal) -> bool {
    match try_registry_lock(session_id) {
        Ok(Some(registry)) => registry.refusal_still_applies(refusal),
        Ok(None) | Err(_) => true,
    }
}
impl WorkerRecord {
    #[expect(
        clippy::too_many_arguments,
        reason = "The worker record captures launch inputs and ownership in one snapshot"
    )]
    pub fn new(
        session_id: String,
        pid: u32,
        socket_path: PathBuf,
        agent_name: String,
        agent_key: String,
        cwd: PathBuf,
        model: Option<String>,
        additional_dirs: Vec<PathBuf>,
        provider_env_keys: Vec<String>,
        stored_acp_session_id: Option<String>,
        source_profile: Option<String>,
    ) -> Self {
        Self {
            runner_version: RUNNER_VERSION,
            control_protocol_version: None,
            build_version: crate::build_info::build_version().to_string(),
            session_id,
            pid,
            runner_identity: crate::process::process_birth_identity(pid).ok().flatten(),
            socket_path,
            agent_name,
            agent_key,
            cwd,
            model,
            additional_dirs,
            provider_env_keys,
            stored_acp_session_id,
            source_profile,
            prime_runtime: None,
            generation: 0,
            proxy: None,
            degraded: None,
            adapter_compat: None,
            execution: None,
            switched_from: None,
            scope: ScopeOwnership::Unscoped,
            started_at: now_secs(),
            last_attached_at: None,
            detached_at: None,
        }
    }

    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }
}

#[cfg(test)]
pub(crate) fn persisted_sample() -> serde_json::Value {
    let declared = serde_json::json!({
        "expected_agent_name": "claude",
        "min_version": "1.0.0",
        "steering_min_version": "2.0.0",
    });
    crate::session::test_support::round_trip_sample::<WorkerRecord>(serde_json::json!({
        "runner_version": RUNNER_VERSION,
        "build_version": "1.2.3",
        "session_id": "abcd1234",
        "pid": 4_000_000_000_u32,
        "runner_identity": {"boot_id": "boot", "start_id": "start"},
        "socket_path": "/run/worker.sock",
        "agent_name": "Claude",
        "agent_key": "claude",
        "cwd": "/work",
        "model": "opus",
        "additional_dirs": ["/extra"],
        "provider_env_keys": ["ANTHROPIC_API_KEY"],
        "stored_acp_session_id": "acp",
        "source_profile": "default",
        "prime_runtime": crate::process::prime::persisted_sample(),
        "generation": 5_000_000_000_u64,
        "proxy": {
            "plugin_id": "aoe.proxy",
            "command": "proxy",
            "args": ["--x"],
            "failure_policy": "neutral_boot",
            "display_name": "Proxy",
            "compat": {"agent_names": ["claude"], "min_version": "1.0.0"},
            "adapter": declared.clone(),
        },
        "adapter_compat": declared,
        "execution": {
            "clear_aliases": ["/reset"],
            "compact_aliases": ["/compact"],
            "clear_requires_driven_reset": true,
            "yolo_mode_id": "bypass",
            "legacy_mode_fallback": false,
        },
        "switched_from": {"agent": "claude", "provider": "vertex"},
        "degraded": "Proxy",
        "scope": {"state": "owned", "unit": "u"},
        "started_at": 5_000_000_000_u64,
        "last_attached_at": 5_000_000_001_u64,
        "detached_at": 5_000_000_002_u64,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeAuthority {
    Automatic,
    Explicit,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StopIntent {
    pid: u32,
    generation: u64,
    token: String,
}

#[derive(Debug, thiserror::Error)]
#[error("worker registry admission is busy")]
pub struct RegistryBusy;

pub struct RegistryGuard<'a> {
    session_id: &'a str,
    _file: std::fs::File,
}

impl RegistryGuard<'_> {
    pub fn record(&self) -> Result<Option<WorkerRecord>> {
        load_strict_unlocked(self.session_id)
    }

    pub fn stop(&self) -> Result<Option<StopIntent>> {
        stop_intent(self.session_id)
    }

    pub fn claim_stop(&self, observed: &StopIntent) -> Result<Option<WorkerRecord>> {
        if self.stop()?.as_ref() != Some(observed) {
            return Ok(None);
        }
        Ok(self.record()?.filter(|record| {
            record.session_id == self.session_id
                && record.pid == observed.pid
                && record.generation == observed.generation
                && record.runner_identity.is_some()
        }))
    }

    pub fn verify_resume(
        &self,
        authority: ResumeAuthority,
        observed: &Option<StopIntent>,
    ) -> Result<()> {
        let current = self.stop().map_err(|error| error.context(StopSuperseded))?;
        let record = self.record()?;
        anyhow::ensure!(&current == observed, StopSuperseded);
        if current.is_some() {
            anyhow::ensure!(authority == ResumeAuthority::Explicit, StopSuperseded);
            anyhow::ensure!(record.is_none(), "worker shutdown remains unsettled");
        }
        Ok(())
    }

    pub fn admit_resume(
        &self,
        authority: ResumeAuthority,
        observed: &Option<StopIntent>,
    ) -> Result<()> {
        self.verify_resume(authority, observed)?;
        if observed.is_some() {
            std::fs::remove_file(stop_path(self.session_id)?)?;
            std::fs::File::open(workers_dir()?)?.sync_all()?;
        }
        Ok(())
    }

    pub fn control_admission(
        &self,
    ) -> std::result::Result<Option<WorkerRecord>, ControlAdmissionRefusal> {
        control_admission_for_record(self.session_id, self.record().map_err(|error| {
            warn!(target: "acp.registry", session = self.session_id, ?error, "control ownership read failed");
            ControlAdmissionRefusal::unconfirmed(None)
        })?)
    }

    pub fn legacy_replacement_record(
        &self,
        attested: &AttestedV5Runner,
    ) -> std::result::Result<WorkerRecord, ControlAdmissionRefusal> {
        let frozen = attested.record();
        let owner = crate::acp::runner_lifecycle::RunnerIdentity::from_record(frozen);
        self.record()
            .ok()
            .flatten()
            .filter(|current| {
                self.session_id == frozen.session_id
                    && same_runner(current, frozen)
                    && current.socket_path == frozen.socket_path
                    && current.runner_version == frozen.runner_version
                    && current.control_protocol_version == frozen.control_protocol_version
                    && current.source_profile == frozen.source_profile
                    && current.stored_acp_session_id == frozen.stored_acp_session_id
                    && current.prime_runtime.is_none()
                    && current.agent_key == frozen.agent_key
                    && current.scope == frozen.scope
                    && current.last_attached_at == frozen.last_attached_at
                    && current.detached_at == frozen.detached_at
                    && is_record_live(current)
            })
            .ok_or_else(|| ControlAdmissionRefusal::unconfirmed(Some(owner)))
    }

    pub fn revalidate_control_record(
        &self,
        frozen: &WorkerRecord,
    ) -> std::result::Result<(), ControlAdmissionRefusal> {
        let owner = crate::acp::runner_lifecycle::RunnerIdentity::from_record(frozen);
        if let Some(refusal) = control_protocol_refusal(frozen) {
            return Err(refusal);
        }
        match self.control_admission() {
            Ok(Some(current))
                if owner.owns_record(&current) && current.socket_path == frozen.socket_path =>
            {
                Ok(())
            }
            Err(refusal) if refusal.owner == Some(owner) => Err(refusal),
            _ => Err(ControlAdmissionRefusal::unconfirmed(Some(owner))),
        }
    }

    pub fn refusal_still_applies(&self, refusal: &ControlAdmissionRefusal) -> bool {
        match self.record() {
            Ok(Some(current)) => refusal.owner.is_some_and(|owner| {
                owner.owns_record(&current)
                    && retained_process_may_be_alive(&current)
                    && current.control_protocol_version == refusal.declared_protocol
                    && refusal.route_fingerprint.is_none_or(|route| {
                        route == control_route_fingerprint(&expected_socket(&current))
                    })
            }),
            Err(_) => {
                refusal.owner.is_none()
                    && refusal.reason == ControlRefusalReason::OwnershipUnconfirmed
            }
            Ok(None) => match refusal.owner {
                Some(owner) => {
                    is_pid_alive(owner.pid)
                        && match crate::process::process_birth_identity(owner.pid) {
                            Ok(Some(birth)) => {
                                Some(crate::process::process_birth_fingerprint(&birth))
                                    == owner.birth_fingerprint
                            }
                            _ => true,
                        }
                }
                None => self.control_admission().is_err(),
            },
        }
    }

    pub fn mark_restart_for(&self, frozen: &WorkerRecord) -> Result<()> {
        anyhow::ensure!(
            frozen.session_id == self.session_id
                && self
                    .record()?
                    .is_some_and(|current| same_runner(&current, frozen)),
            "worker generation changed before marking restart"
        );
        write_restart_marker(self.session_id, frozen.generation)
    }

    pub fn clear_restart_for(&self, frozen: &WorkerRecord) -> Result<bool> {
        let Some(current) = self.record()? else {
            return Ok(false);
        };
        if frozen.session_id != self.session_id
            || frozen.runner_identity.is_none()
            || !same_runner(&current, frozen)
            || peek_restart_marker(self.session_id) != Some(frozen.generation)
        {
            return Ok(false);
        }
        std::fs::remove_file(restart_marker_path(self.session_id)?)?;
        Ok(true)
    }

    pub fn claim_restart_for_owner(
        &self,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
    ) -> Result<bool> {
        if owner.birth_fingerprint.is_none()
            || self
                .record()?
                .as_ref()
                .is_some_and(|record| !owner.owns_record(record))
            || peek_restart_marker(self.session_id) != Some(owner.generation)
        {
            return Ok(false);
        }
        Ok(self.claim_restart() == Some(Some(owner.generation)))
    }

    pub fn claim_restart(&self) -> Option<Option<u64>> {
        let path = restart_marker_path(self.session_id).ok()?;
        let claim = path.with_extension(format!("restart.claim-{}", std::process::id()));
        std::fs::rename(&path, &claim).ok()?;
        let generation = crate::process::worker::read_restart_marker(&claim);
        if let Err(error) = std::fs::remove_file(claim) {
            warn!(target: "acp.registry", session = %self.session_id, %error, "failed to remove claimed restart marker");
        }
        Some(generation)
    }
}

fn stop_path(session_id: &str) -> Result<PathBuf> {
    validate_session_id(session_id)?;
    Ok(workers_dir()?.join(format!("{session_id}.stop")))
}

pub fn stop_intent(session_id: &str) -> Result<Option<StopIntent>> {
    match std::fs::read(stop_path(session_id)?) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .context("reading worker stop intent")
            .map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("reading worker stop intent"),
    }
}

pub fn stop_requested(session_id: &str) -> bool {
    match stop_intent(session_id) {
        Ok(intent) => intent.is_some(),
        Err(error) => {
            warn!(target: "acp.registry", %session_id, %error, "unreadable stop intent retains admission fence");
            true
        }
    }
}

fn same_runner(current: &WorkerRecord, selected: &WorkerRecord) -> bool {
    current.pid == selected.pid
        && current.generation == selected.generation
        && current.runner_identity == selected.runner_identity
        && current.started_at == selected.started_at
}

pub fn request_stop(selected: &WorkerRecord) -> Result<StopIntent> {
    with_registry_admission(&selected.session_id, || {
        let current = load_strict_unlocked(&selected.session_id)?
            .context("worker disappeared before stop admission")?;
        anyhow::ensure!(
            same_runner(&current, selected),
            "worker changed before stop admission"
        );
        let intent = StopIntent {
            pid: selected.pid,
            generation: selected.generation,
            token: uuid::Uuid::new_v4().simple().to_string(),
        };
        crate::session::atomic_write(
            &stop_path(&selected.session_id)?,
            &serde_json::to_vec(&intent)?,
        )?;
        Ok(intent)
    })
}

/// An explicit resume was refused because the stop fence is not the one it observed.
#[derive(Debug, thiserror::Error)]
#[error("worker stop intent fences automatic or superseded resume")]
pub struct StopSuperseded;

pub fn admit_resume(
    session_id: &str,
    authority: ResumeAuthority,
    observed: &Option<StopIntent>,
) -> Result<()> {
    try_registry_lock(session_id)?
        .ok_or(RegistryBusy)?
        .admit_resume(authority, observed)
}

/// Puts back a stop that [`admit_resume`] consumed, unless there is a newer one.
pub fn restore_stop(session_id: &str, consumed: &StopIntent) -> Result<()> {
    with_registry_lock(session_id, || {
        if stop_intent(session_id)?.is_some() {
            return Ok(());
        }
        crate::session::atomic_write(&stop_path(session_id)?, &serde_json::to_vec(consumed)?)
    })
}

pub fn retire_selected(selected: &WorkerRecord) -> Result<()> {
    with_registry_admission(&selected.session_id, || {
        if let Some(current) = load_strict_unlocked(&selected.session_id)? {
            anyhow::ensure!(
                same_runner(&current, selected),
                "worker changed during shutdown; replacement was not retired"
            );
        }
        delete_unlocked(&selected.session_id)
    })
}

pub(crate) fn register_runner(
    record: &WorkerRecord,
    registry: &RegistryGuard<'_>,
) -> Result<tokio::net::UnixListener> {
    anyhow::ensure!(
        registry.session_id == record.session_id,
        "runner registration scope changed"
    );
    anyhow::ensure!(
        stop_intent(&record.session_id)?.is_none(),
        "worker launch cancelled by a stop request"
    );
    anyhow::ensure!(
        load_strict_unlocked(&record.session_id)?.is_none(),
        "previous worker ownership remains"
    );
    anyhow::ensure!(
        record.runner_identity.is_some(),
        "new runner birth identity unavailable"
    );
    let control = crate::process::worker::control_socket_sibling(&record.socket_path);
    anyhow::ensure!(
        crate::process::worker::peer_pid_from_socket(&control).is_none(),
        "worker control socket still has a live owner"
    );
    if control.try_exists()? {
        std::fs::remove_file(&control)?;
    }
    let listener = tokio::net::UnixListener::bind(&control)?;
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o600))?;
    if let Err(error) = save_unlocked(record) {
        _ = std::fs::remove_file(&control);
        return Err(error);
    }
    Ok(listener)
}

pub fn recover_worker(session_id: &str) -> Result<()> {
    let path = record_path(session_id)?;
    let selected = std::fs::read(&path)?;
    let record: Option<WorkerRecord> = serde_json::from_slice(&selected).ok();
    if let Some(record) = &record {
        if let Some(expected) = &record.runner_identity {
            let runner = crate::process::RunnerProcessGuard::capture(
                record.pid,
                Some(crate::process::process_birth_fingerprint(expected)),
            )?;
            anyhow::ensure!(
                !runner.executing()?,
                "original runner or its group is still executing; recovery refused"
            );
        } else {
            anyhow::ensure!(
                record.runner_version < RUNNER_VERSION || !is_pid_alive(record.pid),
                "original runner is still alive or unattested; recovery refused"
            );
            anyhow::ensure!(
                !crate::process::runner_group_executing(record.pid)?,
                "runner group still has executing processes; stop the original execution externally before recovery"
            );
        }
        if record
            .prime_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.proof_path.is_some())
        {
            cleanup_runtime(record)?;
        }
    }
    with_registry_lock(session_id, || {
        anyhow::ensure!(
            std::fs::read(&path)? == selected,
            "worker ownership changed during recovery"
        );
        let control = crate::process::worker::control_socket_sibling(&socket_path_for(session_id)?);
        anyhow::ensure!(
            crate::process::worker::peer_pid_from_socket(&control).is_none(),
            "worker control socket still has a live owner; recovery refused"
        );
        retire_record_files(session_id)
    })
}

pub fn workers_dir() -> Result<PathBuf> {
    let dir = crate::session::get_app_dir()?.join("acp-workers");
    crate::process::worker::ensure_dir(&dir)?;
    Ok(dir)
}

pub fn record_path(session_id: &str) -> Result<PathBuf> {
    crate::process::worker::record_path(&workers_dir()?, session_id)
}

pub fn socket_path_for(session_id: &str) -> Result<PathBuf> {
    crate::process::worker::socket_path(&workers_dir()?, session_id)
}

pub fn log_path_for(session_id: &str) -> Result<PathBuf> {
    crate::process::worker::log_path(&workers_dir()?, session_id)
}

/// Names the launch config file a proxy reads; set on the runner only.
pub const PROXY_LAUNCH_CONFIG_ENV: &str = "AOE_PROXY_LAUNCH_CONFIG";

fn is_proxy_launch_config_of(name: &str, session_id: &str) -> bool {
    // Session ids contain no `.`, so the prefix cannot match another session.
    name.strip_prefix(session_id)
        .is_some_and(|rest| rest.starts_with('.') && rest.ends_with(".proxy-launch"))
}

/// Writes `<id>.<random>.proxy-launch` in the worker dir, owner-only from creation.
/// Not `.json`: the registry scan reads every `*.json` there as a worker record.
pub fn write_proxy_launch_config(session_id: &str, contents: &[u8]) -> Result<PathBuf> {
    use std::io::Write as _;
    crate::process::worker::validate_id(session_id)?;
    let path = workers_dir()?.join(format!(
        "{session_id}.{:016x}.proxy-launch",
        rand::random::<u64>()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .with_context(|| format!("creating proxy launch config {}", path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("writing proxy launch config {}", path.display()))?;
    Ok(path)
}

/// Removes the one config this runner was given, only if it is a launch config
/// of `session_id` directly inside the worker dir. Never scans by session: a
/// replacement runner's newer config must survive.
pub fn remove_proxy_launch_config(session_id: &str, path: &Path) -> Result<()> {
    let dir = workers_dir()?;
    let name = path.file_name().map(|n| n.to_string_lossy());
    anyhow::ensure!(
        path.parent() == Some(dir.as_path())
            && name.is_some_and(|n| is_proxy_launch_config_of(&n, session_id)),
        "refusing to remove {}: not a proxy launch config of this session",
        path.display()
    );
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("removing proxy launch config"),
    }
}

pub fn remove_proxy_launch_configs(session_id: &str) -> Result<()> {
    for entry in std::fs::read_dir(workers_dir()?)? {
        let entry = entry?;
        if is_proxy_launch_config_of(&entry.file_name().to_string_lossy(), session_id) {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("removing proxy launch config"),
            }
        }
    }
    Ok(())
}

pub fn mcp_stamp_path(session_id: &str) -> Result<PathBuf> {
    validate_session_id(session_id)?;
    Ok(workers_dir()?.join(format!("{session_id}.mcp-stamp")))
}

/// A pending restart marker names the runner generation the reconciler may replace.
pub fn restart_marker_path(session_id: &str) -> Result<PathBuf> {
    crate::process::worker::restart_marker_path(&workers_dir()?, session_id)
}

pub fn mark_restart_pending(session_id: &str, generation: u64) -> Result<()> {
    let _guard = try_registry_lock(session_id)?.ok_or(RegistryBusy)?;
    write_restart_marker(session_id, generation)
}

fn write_restart_marker(session_id: &str, generation: u64) -> Result<()> {
    let path = restart_marker_path(session_id)?;
    let staged = path.with_extension(format!("restart.tmp-{}", std::process::id()));
    let publish = || -> std::io::Result<()> {
        std::fs::write(&staged, generation.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&staged, &path)
    };
    if let Err(error) = publish() {
        warn!(target: "acp.registry", session = %session_id, %error, "failed to write restart marker");
        _ = std::fs::remove_file(staged);
        return Err(error.into());
    }
    Ok(())
}

pub fn peek_restart_marker(session_id: &str) -> Option<u64> {
    let path = restart_marker_path(session_id).ok()?;
    crate::process::worker::read_restart_marker(&path)
}

/// Renamed aside before reading, so a marker for a newer runner written in between survives.
/// `None` when absent; `Some(None)` when it names no generation.
pub fn claim_restart_marker(session_id: &str) -> Option<Option<u64>> {
    try_registry_lock(session_id).ok()??.claim_restart()
}

/// A zero marker matches only a zero identity. The file is removed either way.
pub fn take_restart_marker(session_id: &str, generation: u64) -> bool {
    claim_restart_marker(session_id).flatten() == Some(generation)
}

pub fn save(record: &WorkerRecord) -> Result<()> {
    with_registry_lock(&record.session_id, || save_unlocked(record))
}

fn save_unlocked(record: &WorkerRecord) -> Result<()> {
    let current = load_strict_unlocked(&record.session_id)?;
    anyhow::ensure!(
        stop_intent(&record.session_id)?.is_none()
            || current
                .as_ref()
                .is_some_and(|current| same_runner(current, record)),
        "worker publication cancelled by a stop request"
    );
    let path = record_path(&record.session_id)?;
    crate::session::atomic_write(&path, &serde_json::to_vec_pretty(record)?)
        .context("publishing worker record")
}

fn open_registry_lock(session_id: &str) -> Result<std::fs::File> {
    validate_session_id(session_id)?;
    let lock_path = workers_dir()?.join(format!("{session_id}.lock"));
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("opening worker registry lock {}", lock_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        lock_file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!(
                    "setting owner-only permissions on registry lock {}",
                    lock_path.display()
                )
            })?;
    }
    Ok(lock_file)
}

pub fn acquire_registry_lock(session_id: &str) -> Result<std::fs::File> {
    let lock_file = open_registry_lock(session_id)?;
    lock_file
        .lock_exclusive()
        .with_context(|| format!("locking worker registry entry {session_id}"))?;
    Ok(lock_file)
}

pub fn try_registry_lock(session_id: &str) -> Result<Option<RegistryGuard<'_>>> {
    let file = open_registry_lock(session_id)?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(RegistryGuard {
            session_id,
            _file: file,
        })),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub async fn registry_lock_until(
    session_id: &str,
    deadline: tokio::time::Instant,
) -> Result<RegistryGuard<'_>> {
    let file = open_registry_lock(session_id)?;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(RegistryBusy.into());
        }
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {
                return Ok(RegistryGuard {
                    session_id,
                    _file: file,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return Err(RegistryBusy.into());
                }
                tokio::time::sleep_until(deadline.min(now + std::time::Duration::from_millis(2)))
                    .await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn with_registry_admission<T>(
    session_id: &str,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _registry = try_registry_lock(session_id)?.ok_or(RegistryBusy)?;
    operation()
}

pub(crate) fn with_registry_lock<T>(
    session_id: &str,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let lock_file = acquire_registry_lock(session_id)?;
    let result = operation();
    let unlock = fs2::FileExt::unlock(&lock_file)
        .with_context(|| format!("unlocking worker registry entry {session_id}"));
    match (result, unlock) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}

pub fn load(session_id: &str) -> Result<Option<WorkerRecord>> {
    let path = record_path(session_id)?;
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    match serde_json::from_slice::<WorkerRecord>(&bytes) {
        Ok(record) => Ok(Some(record)),
        Err(e) => {
            warn!(
                target: "acp.registry",
                path = %path.display(),
                "failed to parse worker record: {e}; treating as missing"
            );
            Ok(None)
        }
    }
}

/// Locked, strict read for destructive ownership decisions. Unlike [`load`],
/// malformed or unreadable state remains an error instead of looking absent.
pub fn load_strict(session_id: &str) -> Result<Option<WorkerRecord>> {
    try_registry_lock(session_id)?.ok_or(RegistryBusy)?.record()
}
fn load_strict_unlocked(session_id: &str) -> Result<Option<WorkerRecord>> {
    let path = record_path(session_id)?;
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("Unreadable worker ownership at {}. Stop the original runner and all detached native processes externally, then run aoe acp recover {session_id} --confirm-worker-stopped; evidence is retained", path.display()))
            .map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn remove_dead_logs() -> Result<usize> {
    let dir = workers_dir()?;
    let reading = || format!("reading {}", dir.display());
    let mut logs = Vec::new();
    let mut recorded = HashSet::new();
    // Listed before the sessions are read: a session's row is stored before its log exists.
    for entry in std::fs::read_dir(&dir).with_context(reading)? {
        let name = entry.with_context(reading)?.file_name();
        let Some((id, suffix)) = name.to_str().and_then(|name| name.split_once('.')) else {
            continue;
        };
        if id.len() != 16 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            continue;
        }
        let rotated = suffix
            .strip_prefix("log.")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if suffix == "json" {
            recorded.insert(id.to_string());
        } else if suffix == "log" || rotated {
            logs.push((id.to_string(), dir.join(&name)));
        }
    }
    if logs.is_empty() {
        return Ok(0);
    }
    let owned = {
        let _identity = crate::session::acquire_session_identity_lock()?;
        let app_dir = crate::session::get_app_dir()?;
        crate::session::sandbox_store_reclaim::owned_ids(&app_dir, &[])?
    };
    let mut removed = 0;
    for (id, path) in logs {
        if owned.contains(&id) || recorded.contains(&id) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                warn!(target: "acp.registry", path = %path.display(), %error, "failed to delete a dead session's log")
            }
        }
    }
    Ok(removed)
}

pub fn list() -> Result<Vec<WorkerRecord>> {
    let dir = workers_dir()?;
    let mut out = Vec::new();
    let read = match std::fs::read_dir(&dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    for entry in read.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        match serde_json::from_slice::<WorkerRecord>(&bytes) {
            Ok(rec) => out.push(rec),
            Err(e) => {
                warn!(
                    target: "acp.registry",
                    path = %path.display(),
                    "skipping unparseable worker record: {e}"
                );
            }
        }
    }
    Ok(out)
}

pub fn delete(session_id: &str) -> Result<()> {
    with_registry_lock(session_id, || delete_unlocked(session_id))
}

fn delete_unlocked(session_id: &str) -> Result<()> {
    load_strict_unlocked(session_id)?;
    retire_record_files(session_id)
}

fn retire_record_files(session_id: &str) -> Result<()> {
    remove_runner_sockets(&socket_path_for(session_id)?)?;
    remove_proxy_launch_configs(session_id)?;
    let path = record_path(session_id)?;
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("retiring worker ownership record"),
    }
    std::fs::File::open(workers_dir()?)?.sync_all()?;
    let log = log_path_for(session_id)?;
    if matches!(std::fs::metadata(&log), Ok(metadata) if metadata.len() == 0) {
        _ = std::fs::remove_file(log);
    }
    Ok(())
}

/// A replacement save uses the same lock, so it lands either before the check or after cleanup.
pub fn delete_if_owned(session_id: &str, owner_pid: u32) -> Result<bool> {
    with_registry_lock(session_id, || match load_strict_unlocked(session_id)? {
        Some(record) if record.pid == owner_pid => {
            delete_unlocked(session_id)?;
            Ok(true)
        }
        Some(record) => {
            debug!(
                target: "acp.registry",
                session = %session_id,
                owner_pid,
                current_pid = record.pid,
                "skipping cleanup owned by a replacement runner"
            );
            Ok(false)
        }
        None => Ok(false),
    })
}

fn update_if_owned(
    session_id: &str,
    owner_pid: u32,
    update: impl FnOnce(&mut WorkerRecord),
) -> Result<bool> {
    with_registry_lock(session_id, || {
        let Some(mut record) = load_strict_unlocked(session_id)? else {
            return Ok(false);
        };
        if record.pid != owner_pid {
            return Ok(false);
        }
        update(&mut record);
        save_unlocked(&record)?;
        Ok(true)
    })
}

fn delete_if_absent(session_id: &str) -> Result<bool> {
    with_registry_lock(session_id, || {
        if load_strict_unlocked(session_id)?.is_some() {
            return Ok(false);
        }
        delete_unlocked(session_id)?;
        Ok(true)
    })
}

pub fn mark_attached(session_id: &str, owner_pid: u32) {
    if let Err(error) = update_if_owned(session_id, owner_pid, |record| {
        record.last_attached_at = Some(now_secs());
        record.detached_at = None;
    }) {
        debug!(
            target: "acp.registry",
            session = %session_id,
            "failed to update last_attached_at: {error}"
        );
    }
}

pub fn mark_detached(session_id: &str, owner_pid: u32) {
    if let Err(error) = update_if_owned(session_id, owner_pid, |record| {
        record.detached_at = Some(now_secs());
    }) {
        debug!(
            target: "acp.registry",
            session = %session_id,
            "failed to update detached_at: {error}"
        );
    }
}

pub fn update_stored_acp_session_id(session_id: &str, owner_pid: u32, acp_id: &str) -> Result<()> {
    anyhow::ensure!(!acp_id.is_empty(), "ACP session id must not be empty");
    let updated = update_if_owned(session_id, owner_pid, |record| {
        record.stored_acp_session_id = Some(acp_id.to_string());
    })?;
    anyhow::ensure!(updated, "runner no longer owns its registry record");
    Ok(())
}

/// A live registry owner has the recorded birth, is still executing (not a zombie) and has
/// its expected socket.
pub fn is_record_live(rec: &WorkerRecord) -> bool {
    is_record_executing(rec) && socket_exists(&expected_socket(rec))
}

/// Whether the record's runner process still executes, with or without its socket.
pub fn is_record_executing(rec: &WorkerRecord) -> bool {
    let same_birth = rec.runner_identity.as_ref().is_none_or(|expected| {
        crate::process::process_birth_identity(rec.pid)
            .map(|actual| actual.as_ref() == Some(expected))
            .unwrap_or(false)
    });
    // An unreadable state stays live: "not live" lets teardown and purge proceed.
    let executing =
        crate::process::process_executing(rec.pid).unwrap_or_else(|_| is_pid_alive(rec.pid));
    same_birth && executing
}

/// A scope from an earlier boot is gone, and asking systemd about it could fail.
fn exited_this_boot(rec: &WorkerRecord) -> bool {
    let Some(expected) = &rec.runner_identity else {
        return false;
    };
    crate::process::boot_id().as_ref() == Some(&expected.boot_id)
        && (crate::process::process_birth_identity(rec.pid)
            .is_ok_and(|actual| actual.as_ref() != Some(expected))
            || crate::process::process_executing(rec.pid).is_ok_and(|executing| !executing))
}

fn expected_socket(rec: &WorkerRecord) -> std::path::PathBuf {
    if rec.runner_version >= 2 {
        crate::process::worker::control_socket_sibling(&rec.socket_path)
    } else {
        rec.socket_path.clone()
    }
}

pub(crate) fn remove_runner_sockets(socket_path: &Path) -> Result<()> {
    for path in [
        socket_path.to_path_buf(),
        crate::process::worker::control_socket_sibling(socket_path),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("retiring worker socket {}", path.display()))
            }
        }
    }
    Ok(())
}

#[cfg(any(test, debug_assertions))]
pub fn touch_live_socket(socket_path: &Path) {
    let rec_shaped = WorkerRecord {
        runner_version: RUNNER_VERSION,
        socket_path: socket_path.to_path_buf(),
        ..WorkerRecord::new(
            "probe".into(),
            0,
            socket_path.to_path_buf(),
            String::new(),
            String::new(),
            PathBuf::new(),
            None,
            vec![],
            vec![],
            None,
            None,
        )
    };
    std::fs::write(expected_socket(&rec_shaped), b"").expect("touch live socket");
}

pub fn is_runner_current(rec: &WorkerRecord) -> bool {
    rec.runner_version == RUNNER_VERSION
}

/// Not folded into `is_record_live`: a busy stale worker must not look dead.
pub fn is_build_current(rec: &WorkerRecord) -> bool {
    rec.build_version == crate::build_info::build_version()
}

pub fn worker_state_label(rec: &WorkerRecord, live: bool) -> &'static str {
    if !live {
        "dead"
    } else if rec
        .detached_at
        .is_some_and(|detached| rec.last_attached_at.unwrap_or(0) <= detached)
    {
        "detached"
    } else {
        "attached"
    }
}

fn socket_exists(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Falls back to `SO_PEERCRED` only when `load` errors; `Ok(None)` means the runner is gone.
pub fn pid_source_for(session_id: &str) -> Option<u32> {
    match load(session_id) {
        Ok(Some(record)) => (record.pid > 0).then_some(record.pid),
        Ok(None) => None,
        Err(error) => {
            let base = socket_path_for(session_id).ok()?;
            let control = crate::process::worker::control_socket_sibling(&base);
            let pid = crate::process::worker::peer_pid_from_socket(&control)
                .or_else(|| crate::process::worker::peer_pid_from_socket(&base));
            match pid {
                Some(peer_pid) => warn!(
                    target: "acp.registry",
                    session = %session_id,
                    pid = peer_pid,
                    "worker registry unreadable; recovered runner PID from its socket: {error}"
                ),
                None => warn!(
                    target: "acp.registry",
                    session = %session_id,
                    "worker registry unreadable and no peer PID was available: {error}"
                ),
            }
            pid
        }
    }
}

/// Settles a selected runner and its native runtime before retiring ownership.
pub fn terminate(session_id: &str) -> Result<()> {
    if let Some(record) = load(session_id)? {
        settle_runner_sync(&record, std::time::Duration::from_secs(2))?;
        cleanup_runtime(&record)?;
        retire_selected(&record)
    } else {
        delete_if_absent(session_id).map(|_| ())
    }
}

fn settle_runner_sync(record: &WorkerRecord, grace: std::time::Duration) -> Result<()> {
    let fingerprint = if let Some(expected) = &record.runner_identity {
        let current_boot = crate::process::boot_id()
            .ok_or_else(|| anyhow::anyhow!("current boot identity unavailable"))?;
        if current_boot != expected.boot_id {
            return Ok(());
        }
        Some(crate::process::process_birth_fingerprint(expected))
    } else {
        let before = crate::process::runner_birth_identity(record.pid)?;
        if before.is_some() {
            anyhow::ensure!(crate::process::worker::peer_pid_from_socket(&expected_socket(record)) == Some(record.pid),
                "Legacy runner identity is unattested; use aoe acp recover {} --confirm-worker-stopped after external settlement", record.session_id);
            anyhow::ensure!(
                crate::process::runner_birth_identity(record.pid)? == before,
                "runner incarnation changed while attesting its control socket"
            );
        }
        before.map(|identity| crate::process::process_birth_fingerprint(&identity))
    };
    crate::process::RunnerProcessGuard::capture(record.pid, fingerprint)
        .and_then(|runner| runner.settle(grace))
        .with_context(|| format!("runner termination unproven; stop the original execution externally, then run aoe acp recover {} --confirm-worker-stopped", record.session_id))
}

pub async fn settle_runner(record: &WorkerRecord, grace: std::time::Duration) -> Result<()> {
    let record = record.clone();
    tokio::task::spawn_blocking(move || settle_runner_sync(&record, grace)).await?
}

/// Settles the selected generation before replacement.
pub async fn terminate_and_wait(session_id: &str) -> anyhow::Result<()> {
    if let Some(record) = load(session_id)? {
        terminate_record_and_wait(record, ()).await
    } else {
        delete_if_absent(session_id)?;
        Ok(())
    }
}

/// Holds the cleanup claim in both the async owner and any uncancellable blocking operation.
pub async fn terminate_record_and_wait(
    record: WorkerRecord,
    cleanup_guard: impl Clone + Send + 'static,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        load(&record.session_id)?.is_some_and(|current| same_runner(&current, &record)),
        "worker generation changed before termination"
    );
    let blocking_guard = cleanup_guard.clone();
    let record = tokio::task::spawn_blocking(move || {
        let _guard = blocking_guard;
        // A runner that died by itself (an OOM kill) leaves its scope running.
        if exited_this_boot(&record) && matches!(record.scope, ScopeOwnership::Owned { .. }) {
            crate::process::systemd::retire_scope(&record.session_id, &record.scope)?;
        }
        settle_runner_sync(&record, std::time::Duration::from_secs(2))?;
        cleanup_runtime(&record)?;
        Ok::<_, anyhow::Error>(record)
    })
    .await??;
    retire_selected(&record)?;
    drop(cleanup_guard);
    Ok(())
}

pub fn cleanup_runtime(record: &WorkerRecord) -> anyhow::Result<()> {
    anyhow::ensure!(
        !(record.agent_key == "prime-agent" || record.prime_runtime.is_some())
            || record.prime_runtime.as_ref().is_some_and(|runtime| runtime.proof_path.is_some()),
        "Prime worker has no generation-owned native route. Stop the original execution's native processes externally and wait for its runner to exit, then run aoe acp recover {} --confirm-prime-stopped; AoE cannot verify that shutdown.",
        record.session_id
    );
    if let Some(runtime) = &record.prime_runtime {
        runtime.cleanup()?;
    }
    Ok(())
}

/// Retires only missing-route Prime evidence after the caller confirms external native shutdown.
pub fn recover_untracked_prime(selected: &WorkerRecord) -> Result<()> {
    with_registry_lock(&selected.session_id, || {
        let current = load_strict_unlocked(&selected.session_id)?
            .ok_or_else(|| anyhow::anyhow!("worker record disappeared before recovery"))?;
        anyhow::ensure!(
            same_runner(&current, selected),
            "worker generation changed before recovery"
        );
        anyhow::ensure!(
            (current.agent_key == "prime-agent" || current.prime_runtime.is_some())
                && current
                    .prime_runtime
                    .as_ref()
                    .is_none_or(|runtime| runtime.proof_path.is_none()),
            "recovery is only for Prime records without a native ownership route"
        );
        anyhow::ensure!(
            current.runner_identity.as_ref().map_or_else(
                || Ok(!is_pid_alive(current.pid)),
                |expected| crate::process::runner_birth_identity(current.pid)
                    .map(|actual| actual.as_ref() != Some(expected))
            )?,
            "runner is still alive; recovery refused"
        );
        delete_unlocked(&selected.session_id)
    })
}

pub fn delete_if_owned_by(
    session_id: &str,
    identity: crate::acp::runner_lifecycle::RunnerIdentity,
) -> bool {
    with_registry_lock(session_id, || match load_strict_unlocked(session_id)? {
        Some(rec) if identity.disowns_record(&rec) => {
            debug!(
                target: "acp.registry",
                session = %session_id,
                current_pid = rec.pid,
                "leaving registry entry; it belongs to a replacement runner"
            );
            Ok(true)
        }
        Some(rec) if !identity.owns_record(&rec) => Ok(false),
        _ => delete_unlocked(session_id).map(|()| true),
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    #[test]
    #[cfg(target_os = "linux")]
    #[serial]
    fn cold_orphan_recovery_requires_external_group_settlement_and_preserves_live_owners() {
        use std::io::BufRead as _;
        use std::os::unix::process::CommandExt as _;
        let root = TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let mut leader = KillOnDrop(
            std::process::Command::new("bash")
                .args(["-c", "sleep 600 & printf '%s\\n' \"$!\"; read -r ignored"])
                .process_group(0)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut line = String::new();
        std::io::BufReader::new(leader.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let member_pid = line.trim().parse::<u32>().unwrap();
        let member = crate::process::PrimeProcessIdentity {
            pid: member_pid,
            start_id: crate::process::process_birth_identity(member_pid)
                .unwrap()
                .unwrap()
                .start_id,
        };
        struct Member(crate::process::PrimeProcessIdentity);
        impl Drop for Member {
            fn drop(&mut self) {
                _ = crate::process::fence_processes(
                    std::slice::from_ref(&self.0),
                    std::time::Duration::ZERO,
                );
            }
        }
        let member = Member(member);
        let record = new_record(
            "cold-orphan",
            leader.0.id(),
            socket_path_for("cold-orphan").unwrap(),
        );
        save(&record).unwrap();
        let path = record_path(&record.session_id).unwrap();
        let original = std::fs::read(&path).unwrap();
        assert!(recover_worker(&record.session_id).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        drop(leader.0.stdin.take());
        leader.0.wait().unwrap();
        assert!(crate::process::runner_group_executing(record.pid).unwrap());
        assert!(terminate(&record.session_id).is_err());
        assert!(recover_worker(&record.session_id).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        crate::process::fence_processes(std::slice::from_ref(&member.0), std::time::Duration::ZERO)
            .unwrap();
        assert!(!crate::process::runner_group_executing(record.pid).unwrap());
        recover_worker(&record.session_id).unwrap();
        assert!(load(&record.session_id).unwrap().is_none());
    }

    #[tokio::test]
    #[serial]
    async fn stale_birth_never_signals_a_reused_runner_pid() {
        use crate::acp::runner_lifecycle::{ProcessControl, RunnerIdentity, SystemProcessControl};
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::process::CommandExt as _;
        let root = TempDir::with_prefix_in("aoe-birth-", "/tmp").unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let mut child = KillOnDrop(
            std::process::Command::new("cat")
                .process_group(0)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        child
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"ready\n")
            .unwrap();
        let mut ready = String::new();
        std::io::BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        let mut stale = new_record("reused", child.0.id(), socket_path_for("reused").unwrap());
        stale.runner_identity.as_mut().unwrap().start_id = "obsolete-birth".into();
        save(&stale).unwrap();
        let identity = RunnerIdentity::from_record(&stale);
        let control = SystemProcessControl::default();
        control.terminate_group(identity);
        control.kill_group(identity);
        assert!(!control.is_alive(identity));
        settle_runner(&stale, std::time::Duration::ZERO)
            .await
            .unwrap();
        assert!(child.0.try_wait().unwrap().is_none());
        assert!(!is_record_live(&stale));
        terminate_and_wait("reused").await.unwrap();
        assert!(load("reused").unwrap().is_none());
        assert!(child.0.try_wait().unwrap().is_none());
        control.forget(identity);
    }

    #[tokio::test]
    #[serial]
    async fn durable_stop_fences_publication_and_only_latest_explicit_resume_clears_it() {
        let root = TempDir::with_prefix_in("aoe-stop-", "/tmp").unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let id = "stop-cas";
        let socket = socket_path_for(id).unwrap();
        let record = new_record(id, std::process::id(), socket.clone()).with_generation(1);
        save(&record).unwrap();
        let control = crate::process::worker::control_socket_sibling(&socket);
        let listener = std::os::unix::net::UnixListener::bind(&control).unwrap();
        let first = request_stop(&record).unwrap();
        assert!(admit_resume(id, ResumeAuthority::Automatic, &Some(first.clone())).is_err());
        // Matching intent but an unsettled record: a refusal, not a superseded stop.
        let unsettled =
            admit_resume(id, ResumeAuthority::Explicit, &Some(first.clone())).unwrap_err();
        assert!(!unsettled.is::<StopSuperseded>());
        let replacement = record.clone().with_generation(2);
        assert!(register_runner(&replacement, &try_registry_lock(id).unwrap().unwrap()).is_err());
        assert_eq!(
            crate::process::worker::peer_pid_from_socket(&control),
            Some(std::process::id())
        );
        let latest = request_stop(&record).unwrap();
        drop(listener);
        retire_selected(&record).unwrap();
        let superseded = admit_resume(id, ResumeAuthority::Explicit, &Some(first)).unwrap_err();
        assert!(superseded.is::<StopSuperseded>());
        assert!(stop_requested(id));
        admit_resume(id, ResumeAuthority::Explicit, &Some(latest)).unwrap();
        let listener =
            register_runner(&replacement, &try_registry_lock(id).unwrap().unwrap()).unwrap();
        assert!(!stop_requested(id));
        assert_eq!(load(id).unwrap().unwrap().generation, 2);
        let newer = request_stop(&replacement).unwrap();
        assert!(retire_selected(&record).is_err());
        assert_eq!(stop_intent(id).unwrap(), Some(newer));
        assert_eq!(load(id).unwrap().unwrap().generation, 2);
        drop(listener);
    }

    #[test]
    #[serial]
    fn malformed_record_remains_an_admission_fence_until_confirmed_recovery() {
        with_temp_home(|| {
            let id = "corrupt";
            let path = record_path(id).unwrap();
            let bytes = b"{\"pid\":";
            std::fs::write(&path, bytes).unwrap();
            let socket = socket_path_for(id).unwrap();
            let control = crate::process::worker::control_socket_sibling(&socket);
            let listener = std::os::unix::net::UnixListener::bind(&control).unwrap();
            let replacement = new_record(id, std::process::id(), socket);
            assert!(load_strict(id).is_err());
            assert!(save(&replacement).is_err());
            assert!(delete(id).is_err());
            assert!(recover_worker(id).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(
                crate::process::worker::peer_pid_from_socket(&control),
                Some(std::process::id())
            );
            let proof = workers_dir().unwrap().join(".unreadable.prime-proof");
            std::fs::write(&proof, b"unidentified native ownership").unwrap();
            drop(listener);
            recover_worker(id).unwrap();
            assert!(!path.exists());
            assert!(!control.exists());
            assert_eq!(
                std::fs::read(proof).unwrap(),
                b"unidentified native ownership"
            );
            save(&replacement).unwrap();
            assert_eq!(load(id).unwrap().unwrap().pid, replacement.pid);
        });
    }

    #[test]
    #[serial]
    fn retirement_error_preserves_the_selected_record_until_socket_disposal_succeeds() {
        with_temp_home(|| {
            let id = "retire-error";
            let socket = socket_path_for(id).unwrap();
            let record = new_record(id, i32::MAX as u32, socket.clone());
            save(&record).unwrap();
            let control = crate::process::worker::control_socket_sibling(&socket);
            std::fs::create_dir(&control).unwrap();
            assert!(retire_selected(&record).is_err());
            assert_eq!(load(id).unwrap().unwrap().started_at, record.started_at);
            std::fs::remove_dir(control).unwrap();
            retire_selected(&record).unwrap();
            assert!(load(id).unwrap().is_none());
        });
    }
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn runner_settlement_accepts_unreaped_leaders_but_still_terminates_live_group_members() {
        use std::io::BufRead as _;
        use std::os::unix::process::CommandExt as _;
        use std::time::{Duration, Instant};
        struct OwnedGroup(std::process::Child);
        impl Drop for OwnedGroup {
            fn drop(&mut self) {
                crate::process::worker::kill_process_group(self.0.id());
                _ = self.0.wait();
            }
        }
        for member in [false, true] {
            let script = if member {
                "sleep 600 & printf 'ready\n'; read -r ignored"
            } else {
                "printf 'ready\n'; read -r ignored"
            };
            let mut leader = OwnedGroup(
                std::process::Command::new("bash")
                    .args(["-c", script])
                    .process_group(0)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let pid = leader.0.id();
            let mut line = String::new();
            std::io::BufReader::new(leader.0.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "ready\n");
            drop(leader.0.stdin.take());
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let stat = std::fs::read(format!("/proc/{pid}/stat")).unwrap();
                let offset = stat.windows(2).rposition(|pair| pair == b") ").unwrap();
                if stat[offset + 2] == b'Z' {
                    break;
                }
                assert!(Instant::now() < deadline, "leader did not exit");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(is_pid_alive(pid));
            assert_eq!(crate::process::runner_group_executing(pid).unwrap(), member);
            let record = new_record("owned-group", pid, PathBuf::from("/tmp/unused-control"));
            settle_runner(&record, Duration::from_millis(100))
                .await
                .unwrap();
            assert!(!crate::process::runner_group_executing(pid).unwrap());
            assert!(is_pid_alive(pid));
        }
    }

    /// A zombie runner's own group can outlive it, so the record reads dead while the guard,
    /// which settles the group, still sees it executing.
    #[test]
    #[serial]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_zombie_runner_is_not_live_while_its_group_still_executes() {
        use std::io::BufRead as _;
        use std::os::unix::process::CommandExt as _;
        use std::time::{Duration, Instant};
        struct Group(Option<std::process::Child>);
        impl Drop for Group {
            fn drop(&mut self) {
                if let Some(mut leader) = self.0.take() {
                    crate::process::worker::kill_process_group(leader.id());
                    _ = leader.wait();
                }
            }
        }
        // The guard can attest a zombie leader's group only on Linux.
        let members: &[bool] = if cfg!(target_os = "linux") {
            &[false, true]
        } else {
            &[false]
        };
        with_temp_home(|| {
            for &member in members {
                let script = if member {
                    "sleep 600 & printf 'ready\n'; read -r ignored"
                } else {
                    "printf 'ready\n'; read -r ignored"
                };
                let mut group = Group(Some(
                    std::process::Command::new("bash")
                        .args(["-c", script])
                        .process_group(0)
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .spawn()
                        .unwrap(),
                ));
                let leader = group.0.as_mut().unwrap();
                let pid = leader.id();
                let mut line = String::new();
                std::io::BufReader::new(leader.stdout.take().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                assert_eq!(line, "ready\n");
                let record = new_record(
                    "zombie-runner",
                    pid,
                    socket_path_for("zombie-runner").unwrap(),
                );
                touch_live_socket(&record.socket_path);
                assert!(
                    is_record_live(&record),
                    "member {member}: a running runner is live"
                );
                assert!(retained_process_may_be_alive(&record));

                drop(leader.stdin.take());
                let deadline = Instant::now() + Duration::from_secs(5);
                while crate::process::process_executing(pid).unwrap() {
                    assert!(
                        Instant::now() < deadline,
                        "member {member}: leader did not exit"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }
                assert!(is_pid_alive(pid), "member {member}: the leader is unreaped");
                assert!(
                    !is_record_live(&record),
                    "member {member}: a zombie runner is not live"
                );
                assert!(
                    !retained_process_may_be_alive(&record),
                    "member {member}: a zombie runner cannot accept a retained attachment"
                );
                if member {
                    let fingerprint = record
                        .runner_identity
                        .as_ref()
                        .map(crate::process::process_birth_fingerprint);
                    let guard =
                        crate::process::RunnerProcessGuard::capture(pid, fingerprint).unwrap();
                    assert!(
                        guard.executing().unwrap(),
                        "its live child keeps the group executing"
                    );
                }

                drop(group);
                assert!(
                    !crate::process::process_executing(pid).unwrap(),
                    "member {member}: reaped"
                );
            }
        });
    }

    struct KillOnDrop(std::process::Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            _ = self.0.kill();
            _ = self.0.wait();
        }
    }

    fn with_temp_home<F: FnOnce()>(f: F) {
        // Keep worker socket paths below macOS sun_path limits.
        let tmp = TempDir::with_prefix_in("aoe-registry-", "/tmp").unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        f();
    }

    #[test]
    #[serial]
    fn prime_recovery_requires_untracked_dead_exact_generation() {
        with_temp_home(|| {
            let mut selected = new_record("recovery-prime", i32::MAX as u32, "/tmp/unused.sock");
            selected.agent_key = "prime-agent".into();
            selected.generation = 7;
            for case in [
                "live",
                "tracked",
                "unattested",
                "non-prime",
                "superseded",
                "legacy",
            ] {
                let mut current = selected.clone();
                match case {
                    "live" => current.pid = std::process::id(),
                    "tracked" => {
                        current.prime_runtime = Some(
                            crate::process::prime::PrimeRuntime::new(
                                "/bin/false".into(),
                                "/tmp/store".into(),
                                None,
                            )
                            .unwrap(),
                        )
                    }
                    "unattested" => {
                        let mut runtime = crate::process::prime::PrimeRuntime::new(
                            "/bin/false".into(),
                            "/tmp/store".into(),
                            None,
                        )
                        .unwrap();
                        runtime.proof_path = None;
                        current.prime_runtime = Some(runtime);
                    }
                    "non-prime" => current.agent_key = "aoe-agent".into(),
                    "superseded" => current.generation += 1,
                    _ => {}
                }
                save(&current).unwrap();
                let snapshot = if case == "superseded" {
                    &selected
                } else {
                    &current
                };
                let result = recover_untracked_prime(snapshot);
                if case == "legacy" || case == "unattested" {
                    result.unwrap();
                    assert!(load(&current.session_id).unwrap().is_none());
                } else {
                    assert!(result.is_err(), "{case}");
                    let retained = load(&current.session_id).unwrap().unwrap();
                    assert_eq!(
                        (retained.pid, retained.generation),
                        (current.pid, current.generation)
                    );
                }
            }
        });
    }

    /// A minimal record; tests that care about other fields set them on the result.
    fn new_record(session_id: &str, pid: u32, socket: impl Into<PathBuf>) -> WorkerRecord {
        WorkerRecord::new(
            session_id.into(),
            pid,
            socket.into(),
            "aoe-agent".into(),
            "aoe-agent".into(),
            PathBuf::from("/repo"),
            None,
            vec![],
            vec![],
            None,
            None,
        )
    }

    #[test]
    #[serial]
    fn empty_stored_acp_session_id_is_rejected_without_data_loss() {
        with_temp_home(|| {
            let mut rec = new_record("sess-empty-acp", 1, "/tmp/sess-empty-acp.sock");
            rec.stored_acp_session_id = Some("initial-acp".into());
            save(&rec).unwrap();
            let error = update_stored_acp_session_id("sess-empty-acp", 1, "")
                .expect_err("empty session ids are invalid");
            assert!(error.to_string().contains("must not be empty"));
            let loaded = load("sess-empty-acp").unwrap().unwrap();
            assert_eq!(loaded.stored_acp_session_id.as_deref(), Some("initial-acp"));
        });
    }

    #[test]
    #[serial]
    fn delete_if_owned_preserves_replacement_record_and_socket() {
        with_temp_home(|| {
            let session_id = "replacement";
            let socket = socket_path_for(session_id).unwrap();
            touch_live_socket(&socket);
            let replacement_control = crate::process::worker::control_socket_sibling(&socket);
            let mut record = new_record(session_id, 111, socket);
            save(&record).unwrap();
            record.pid = 222;
            save(&record).unwrap();

            assert!(!delete_if_owned(session_id, 111).unwrap());
            assert_eq!(load(session_id).unwrap().unwrap().pid, 222);
            assert!(replacement_control.exists());
            assert!(delete_if_owned(session_id, 222).unwrap());
            assert!(load(session_id).unwrap().is_none());
            assert!(!replacement_control.exists());
        });
    }

    #[test]
    #[serial]
    fn pid_source_for_falls_back_to_control_socket_on_load_err() {
        with_temp_home(|| {
            let session_id = "sess-load-err";
            let rec = new_record(session_id, 4242, socket_path_for(session_id).unwrap());
            save(&rec).unwrap();
            let rec_path = record_path(session_id).unwrap();
            // A directory keeps path.exists() true while std::fs::read fails, even for root.
            std::fs::remove_file(&rec_path).unwrap();
            std::fs::create_dir(&rec_path).unwrap();
            assert!(
                load(session_id).is_err(),
                "fixture must force load() to return Err"
            );

            let raw_socket = socket_path_for(session_id).unwrap();
            let control_socket = crate::process::worker::control_socket_sibling(&raw_socket);
            let _listener = std::os::unix::net::UnixListener::bind(&control_socket).unwrap();
            assert_eq!(pid_source_for(session_id), Some(std::process::id()));
        });
    }

    #[test]
    #[serial]
    #[cfg(unix)]
    fn live_legacy_records_are_live_but_stale_and_terminate_reaps_them() {
        use std::os::unix::process::CommandExt as _;

        with_temp_home(|| {
            for version in [1, 3] {
                // Isolate the stand-in runner's process group.
                let mut victim = KillOnDrop(
                    std::process::Command::new("sleep")
                        .arg("60")
                        .process_group(0)
                        .spawn()
                        .expect("spawn stand-in runner"),
                );
                let session_id = format!("v{version}sess");
                let sock = workers_dir().unwrap().join(format!("{session_id}.sock"));
                let mut rec = new_record(&session_id, victim.0.id(), sock);
                rec.runner_version = version;
                // Legacy relay and control-only runners use different socket paths.
                std::fs::write(expected_socket(&rec), b"").unwrap();
                save(&rec).unwrap();

                assert!(
                    is_record_live(&rec),
                    "a live legacy runner must not read as dead: its record holds the only copy of the pid"
                );
                assert!(
                    !is_runner_current(&rec),
                    "a legacy runner is a generation behind, so the reconciler must replace it"
                );

                terminate(&session_id).unwrap();

                // Signalled, not merely forgotten.
                let reaped = (0..40).any(|_| {
                    if matches!(victim.0.try_wait(), Ok(Some(_))) {
                        return true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    false
                });
                assert!(
                    reaped,
                    "terminate must signal the live legacy runner, not orphan it"
                );
                assert!(!record_path(&session_id).unwrap().exists());
            }
        });
    }

    #[test]
    #[serial]
    fn restart_publication_refuses_busy_registry_without_a_late_or_silent_write() {
        with_temp_home(|| {
            mark_restart_pending("busy-marker", 7).unwrap();
            let registry = try_registry_lock("busy-marker").unwrap().unwrap();
            let error = mark_restart_pending("busy-marker", 8).unwrap_err();
            assert!(error.is::<RegistryBusy>());
            assert_eq!(peek_restart_marker("busy-marker"), Some(7));
            drop(registry);
            assert_eq!(
                peek_restart_marker("busy-marker"),
                Some(7),
                "a refused publisher cannot mutate after the flock is released"
            );
            mark_restart_pending("busy-marker", 8).unwrap();
            assert_eq!(claim_restart_marker("busy-marker"), Some(Some(8)));
            assert_eq!(peek_restart_marker("busy-marker"), None);
        });
    }

    #[test]
    #[serial]
    fn drained_runner_cannot_replace_the_new_runners_restart_marker() {
        with_temp_home(|| {
            let id = "build-mark";
            let original = new_record(id, 4242, socket_path_for(id).unwrap()).with_generation(7);
            let replacement = original.clone().with_generation(8);
            save(&replacement).unwrap();
            let registry = try_registry_lock(id).unwrap().unwrap();
            registry.mark_restart_for(&replacement).unwrap();

            assert!(registry.mark_restart_for(&original).is_err());
            assert_eq!(peek_restart_marker(id), Some(8));
        });
    }

    #[test]
    #[serial]
    fn restart_marker_authority_is_bound_to_a_generation() {
        with_temp_home(|| {
            assert!(!take_restart_marker("m", 7), "no marker, nothing to take");
            mark_restart_pending("m", 7).unwrap();
            assert_eq!(peek_restart_marker("m"), Some(7));
            assert!(
                !take_restart_marker("m", 8),
                "a marker for another generation grants nothing"
            );
            assert_eq!(peek_restart_marker("m"), None, "but it is still consumed");

            mark_restart_pending("m", 7).unwrap();
            assert!(take_restart_marker("m", 7));
            assert_eq!(peek_restart_marker("m"), None);

            mark_restart_pending("m", 0).unwrap();
            assert!(
                !take_restart_marker("m", 7),
                "a legacy marker grants nothing to a generation it did not name"
            );
            mark_restart_pending("m", 0).unwrap();
            assert!(
                take_restart_marker("m", 0),
                "a legacy marker restarts a legacy (pre-generation) runner"
            );

            let path = restart_marker_path("m").unwrap();
            std::fs::write(&path, b"").unwrap();
            assert_eq!(
                peek_restart_marker("m"),
                None,
                "an empty legacy marker is unbound"
            );
            assert_eq!(
                claim_restart_marker("m"),
                Some(None),
                "a malformed marker is claimed and reported unbound"
            );
            assert!(!path.exists(), "a claim leaves nothing behind");
            assert_eq!(claim_restart_marker("m"), None, "nothing left to claim");

            mark_restart_pending("m", 8).unwrap();
            let claimed = claim_restart_marker("m");
            mark_restart_pending("m", 9).unwrap();
            assert_eq!(claimed, Some(Some(8)));
            assert_eq!(peek_restart_marker("m"), Some(9));
            let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains("restart."))
                .collect();
            assert!(
                leftovers.is_empty(),
                "publication leaves no staging file: {leftovers:?}"
            );
            assert_eq!(claim_restart_marker("m"), Some(Some(9)));
            assert!(!path.exists());
        });
    }

    #[test]
    #[serial]
    fn delete_if_owned_by_leaves_a_replacement_record() {
        with_temp_home(|| {
            let socket = workers_dir().unwrap().join("g.sock");
            let rec = new_record("g", 41, socket).with_generation(3);
            save(&rec).unwrap();
            assert!(
                delete_if_owned_by(
                    "g",
                    crate::acp::runner_lifecycle::RunnerIdentity {
                        pid: 40,
                        generation: 3,
                        ..crate::acp::runner_lifecycle::RunnerIdentity::from_record(&rec)
                    }
                ),
                "other pid: settled without touching"
            );
            assert!(load("g").unwrap().is_some());
            assert!(
                delete_if_owned_by(
                    "g",
                    crate::acp::runner_lifecycle::RunnerIdentity {
                        generation: 4,
                        ..crate::acp::runner_lifecycle::RunnerIdentity::from_record(&rec)
                    }
                ),
                "other generation: settled, kept"
            );
            assert!(load("g").unwrap().is_some());
            assert!(delete_if_owned_by(
                "g",
                crate::acp::runner_lifecycle::RunnerIdentity::from_record(&rec)
            ));
            assert!(load("g").unwrap().is_none());
            assert!(
                delete_if_owned_by(
                    "g",
                    crate::acp::runner_lifecycle::RunnerIdentity::from_record(&rec)
                ),
                "missing record is settled"
            );
        });
    }
    #[tokio::test]
    #[serial]
    #[cfg(target_os = "linux")]
    async fn terminating_a_dead_runner_stops_its_scope() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let systemctl = root.path().join("systemctl");
        std::fs::write(&systemctl, "#!/bin/sh\ncase $2 in\nstop) : > \"$0.stopped\" ;;\nshow) if [ -e \"$0.stopped\" ]; then printf 'LoadState=not-found\\nActiveState=inactive\\nControlGroup=\\n'; else printf 'LoadState=loaded\\nActiveState=active\\nControlGroup=/x\\n'; fi ;;\nesac\n").unwrap();
        std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _env = crate::session::test_support::path_prepended(root.path());
        let mut runner = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let mut record = new_record("dead", runner.id(), socket_path_for("dead").unwrap());
        runner.kill().unwrap();
        runner.wait().unwrap();
        record.scope = ScopeOwnership::Owned {
            unit: "aoe-session-dead-1.scope".into(),
        };
        save(&record).unwrap();
        terminate_and_wait("dead").await.unwrap();
        assert!(root.path().join("systemctl.stopped").exists());
    }

    #[test]
    #[serial]
    #[cfg(unix)]
    fn deferred_termination_preserves_a_replacement_generation() {
        use std::io::BufRead as _;
        use std::os::unix::process::CommandExt as _;
        with_temp_home(|| {
            let mut victim = KillOnDrop(
                std::process::Command::new("sh")
                    .args(["-c", "printf 'ready\n'; exec sleep 60"])
                    .stdout(std::process::Stdio::piped())
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let mut ready = String::new();
            std::io::BufReader::new(victim.0.stdout.take().unwrap())
                .read_line(&mut ready)
                .unwrap();
            assert_eq!(ready, "ready\n");
            let original =
                new_record("deferred", victim.0.id(), "/tmp/deferred.sock").with_generation(1);
            let replacement = original.clone().with_generation(2);
            save(&replacement).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            assert!(runtime
                .block_on(terminate_record_and_wait(original, ()))
                .is_err());
            assert!(victim.0.try_wait().unwrap().is_none());
            assert_eq!(load("deferred").unwrap().unwrap().generation, 2);
        });
    }

    #[test]
    #[serial]
    fn proxy_launch_config_is_owner_only_and_removed_with_its_session() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let path = write_proxy_launch_config("sess-a", b"{}").unwrap();
        let other = write_proxy_launch_config("sess-a-b", b"{}").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");

        retire_record_files("sess-a").unwrap();
        assert!(!path.exists());
        assert!(other.exists(), "a sibling session's config must survive");
    }

    #[test]
    #[serial]
    fn remove_proxy_launch_config_refuses_anything_but_its_own_file() {
        let root = TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let own = write_proxy_launch_config("sess-a", b"{}").unwrap();
        let sibling = write_proxy_launch_config("sess-a-b", b"{}").unwrap();
        let dir = workers_dir().unwrap();
        let foreign = dir.join("sess-a.victim.txt");
        std::fs::write(&foreign, b"x").unwrap();
        let outside = root.path().join("sess-a.1.proxy-launch");
        std::fs::write(&outside, b"x").unwrap();
        let nested = dir.join("sub");
        std::fs::create_dir(&nested).unwrap();
        let nested_cfg = nested.join("sess-a.1.proxy-launch");
        std::fs::write(&nested_cfg, b"x").unwrap();

        for refused in [&foreign, &sibling, &outside, &nested_cfg] {
            assert!(remove_proxy_launch_config("sess-a", refused).is_err());
            assert!(refused.exists(), "{}", refused.display());
        }
        remove_proxy_launch_config("sess-a", &own).unwrap();
        assert!(!own.exists());
        remove_proxy_launch_config("sess-a", &own).unwrap();
    }

    #[test]
    #[serial]
    fn remove_dead_logs_deletes_only_the_logs_of_deleted_sessions() {
        let _home = crate::session::test_support::isolate_app_dir();
        let registry = |profile: &str| {
            let dir = crate::session::get_profile_dir(profile).unwrap();
            dir.join("sessions.json")
        };
        let work = r#"[{"id":"aaaaaaaaaaaaaaaa"}]"#;
        let home = r#"[{"id":"bbbbbbbbbbbbbbbb","trashed_at":"2026-01-01T00:00:00Z"}]"#;
        std::fs::write(registry("work"), work).unwrap();
        std::fs::write(registry("home"), "[{").unwrap();
        let files = [
            ("dddddddddddddddd.log", false),
            ("dddddddddddddddd.log.1", false),
            ("dddddddddddddddd.log.2", false),
            ("dddddddddddddddd.lock", true),
            ("dddddddddddddddd.log.lock", true),
            ("aaaaaaaaaaaaaaaa.log", true),
            ("bbbbbbbbbbbbbbbb.log", true),
            ("cccccccccccccccc.json", true),
            ("cccccccccccccccc.log", true),
            ("None.log", true),
            ("feed.log", true),
            ("__probe__copilot.log", true),
        ];
        let dir = workers_dir().unwrap();
        for (name, _) in files {
            std::fs::write(dir.join(name), "x").unwrap();
        }

        assert!(remove_dead_logs().is_err());
        for (name, _) in files {
            assert!(dir.join(name).exists(), "{name}");
        }

        std::fs::write(registry("home"), home).unwrap();
        assert_eq!(remove_dead_logs().unwrap(), 3);
        for (name, survives) in files {
            assert_eq!(dir.join(name).exists(), survives, "{name}");
        }
    }
}
