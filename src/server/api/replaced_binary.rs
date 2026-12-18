//! The Daemon's record of a newer aoe binary that replaced it, and the restart through that binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Extension, Json, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use super::api_error;
use super::mutation_guard::ElevatedMutationGuard;
use crate::server::principal::{authorize, Capability, Principal};
use crate::server::state::AppState;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplacedBinaryReport {
    pub schema_version: u32,
    pub app_version: String,
    pub build_version: String,
    pub exe: PathBuf,
}

pub(crate) struct ReplacedBinary {
    held: Option<HeldReport>,
    last_id: u64,
    restarting: bool,
    restart_failure: Option<String>,
}

impl Default for ReplacedBinary {
    /// Ids start from the clock, so a report id of an earlier Daemon never matches a new one.
    fn default() -> Self {
        Self {
            held: None,
            last_id: crate::util::now_ms(),
            restarting: false,
            restart_failure: None,
        }
    }
}

impl ReplacedBinary {
    fn holds(&self, report_id: u64) -> bool {
        self.held.as_ref().is_some_and(|held| held.id == report_id)
    }
}

#[derive(Clone)]
struct HeldReport {
    id: u64,
    report: ReplacedBinaryReport,
    file: FileIdentity,
}

/// Tells a rebuild at the reported path from the binary that was reported.
#[derive(Clone, Debug, Default, PartialEq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
}

#[derive(Serialize)]
pub struct ReplacedBinaryStatus {
    pub report_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exe: Option<PathBuf>,
    pub app_version: String,
    pub build_version: String,
    pub schema_version: u32,
    pub daemon_build_version: String,
    pub daemon_schema_version: u32,
    pub can_restart: bool,
    pub restarting: bool,
    pub restart_failure: Option<String>,
}

#[derive(Deserialize)]
pub struct RestartRequest {
    pub report_id: u64,
}

pub async fn report_replaced_binary(
    principal: Option<Extension<Principal>>,
    State(state): State<Arc<AppState>>,
    Json(report): Json<ReplacedBinaryReport>,
) -> Response {
    if !authorize(principal.as_deref(), Capability::ReportReplacedBinary) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let newer = report.schema_version > crate::migrations::current_schema_version();
    let file = if newer {
        runnable_file(report.exe.clone()).await
    } else {
        None
    };
    let Some(file) = file else {
        return api_error(
            StatusCode::CONFLICT,
            "replaced_binary_rejected",
            "The reported binary is not a newer, absolute path to an executable file",
        );
    };
    let mut binary = lock(&state);
    if binary
        .held
        .as_ref()
        .is_none_or(|held| held.report != report || held.file != file)
    {
        binary.last_id += 1;
        binary.restart_failure = None;
        binary.held = Some(HeldReport {
            id: binary.last_id,
            report,
            file,
        });
    }
    StatusCode::NO_CONTENT.into_response()
}

pub async fn restart_daemon(
    _guard: ElevatedMutationGuard,
    State(state): State<Arc<AppState>>,
    Json(request): Json<RestartRequest>,
) -> Response {
    // Detached from the request, so a client that hangs up cannot leave the restart marked running.
    tokio::spawn(async move {
        let (response, _watch) = restart_with(
            state,
            request.report_id,
            || crate::cli::serve::launch_is_replayable(std::process::id()),
            |exe| tokio::process::Command::from(crate::cli::serve::restart_command(exe)).spawn(),
        )
        .await;
        response
    })
    .await
    .unwrap_or_else(|error| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "daemon_restart_failed",
            error.to_string(),
        )
    })
}

pub(crate) async fn replaced_binary_status(state: &AppState) -> Option<ReplacedBinaryStatus> {
    status_with(state, || {
        crate::cli::serve::launch_is_replayable(std::process::id())
    })
    .await
}

async fn status_with(
    state: &AppState,
    replayable: impl FnOnce() -> bool + Send + 'static,
) -> Option<ReplacedBinaryStatus> {
    let (held, restarting, restart_failure) = {
        let binary = lock(state);
        (
            binary.held.clone()?,
            binary.restarting,
            binary.restart_failure.clone(),
        )
    };
    let HeldReport { id, report, file } = held;
    let can_restart = !state.read_only
        && !restarting
        && runnable_file(report.exe.clone()).await == Some(file)
        && tokio::task::spawn_blocking(replayable)
            .await
            .unwrap_or(false);
    Some(ReplacedBinaryStatus {
        report_id: id,
        exe: (!state.read_only).then_some(report.exe),
        app_version: report.app_version,
        build_version: report.build_version,
        schema_version: report.schema_version,
        daemon_build_version: crate::build_info::build_version().to_string(),
        daemon_schema_version: crate::migrations::current_schema_version(),
        can_restart,
        restarting,
        restart_failure,
    })
}

/// Answers the request, and returns the task that records the restart's exit when one started.
pub(crate) async fn restart_with(
    state: Arc<AppState>,
    report_id: u64,
    can_restart: impl FnOnce() -> bool + Send + 'static,
    spawn: impl FnOnce(&Path) -> std::io::Result<tokio::process::Child>,
) -> (Response, Option<tokio::task::JoinHandle<()>>) {
    let refuse = |code: &str, message: &str| {
        let response = api_error(StatusCode::CONFLICT, code, message.to_string());
        (response, None)
    };
    let unavailable = |message: &str| refuse("daemon_restart_unavailable", message);
    let (exe, reported_file) = {
        let mut binary = lock(&state);
        if binary.restarting {
            return unavailable("A restart is already running");
        }
        let Some(held) = &binary.held else {
            return unavailable("No replaced binary has been reported");
        };
        if held.id != report_id {
            return refuse(
                "report_changed",
                "Another binary was reported. Review it before restarting.",
            );
        }
        let reported = (held.report.exe.clone(), held.file.clone());
        binary.restarting = true;
        reported
    };
    if !tokio::task::spawn_blocking(can_restart)
        .await
        .unwrap_or(false)
    {
        lock(&state).restarting = false;
        return unavailable("This Daemon was not started by aoe, so it cannot restart itself");
    }
    let file = runnable_file(exe.clone()).await;
    if file.as_ref() != Some(&reported_file) {
        let mut binary = lock(&state);
        binary.restarting = false;
        if binary.holds(report_id) {
            binary.held = None;
        }
        return match file {
            None => unavailable("The reported binary is no longer an executable file"),
            Some(_) => refuse(
                "report_changed",
                "The reported binary changed on disk since it was reported.",
            ),
        };
    }
    match spawn(&exe) {
        Ok(child) => {
            lock(&state).restart_failure = None;
            let watch = tokio::spawn(record_restart_exit(state, report_id, child));
            let accepted = (StatusCode::ACCEPTED, Json(serde_json::json!({})));
            (accepted.into_response(), Some(watch))
        }
        Err(e) => {
            tracing::warn!(
                target: "http.api.replaced_binary",
                "Restart through {} failed: {e}",
                exe.display()
            );
            lock(&state).restarting = false;
            let response = api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "daemon_restart_failed",
                e.to_string(),
            );
            (response, None)
        }
    }
}

/// A restart that succeeds stops this Daemon, so an exit seen here is one that refused. The wait
/// is async because a blocking one would hold the runtime's shutdown until the restart kills it.
async fn record_restart_exit(
    state: Arc<AppState>,
    report_id: u64,
    mut child: tokio::process::Child,
) {
    let exit = child.wait().await;
    let mut binary = lock(&state);
    binary.restarting = false;
    let failure = match exit {
        Ok(status) if status.success() => return,
        Ok(status) => status.to_string(),
        Err(e) => e.to_string(),
    };
    tracing::warn!(
        target: "http.api.replaced_binary",
        "The restart through the reported binary ended with {failure}; this Daemon keeps running"
    );
    if binary.holds(report_id) {
        binary.restart_failure = Some(failure);
    }
}

fn lock(state: &AppState) -> std::sync::MutexGuard<'_, ReplacedBinary> {
    state
        .replaced_binary
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn runnable_file(exe: PathBuf) -> Option<FileIdentity> {
    tokio::task::spawn_blocking(move || runnable_file_now(&exe))
        .await
        .ok()
        .flatten()
}

fn runnable_file_now(exe: &Path) -> Option<FileIdentity> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = std::fs::metadata(exe).ok()?;
    let runnable = exe.is_absolute() && meta.is_file() && meta.permissions().mode() & 0o111 != 0;
    runnable.then(|| FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.size(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::peer::ConnectionPeer;
    use axum::body::Body;
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;
    use tower::ServiceExt;

    fn file_with_mode(dir: &Path, name: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn rebuild(exe: &Path) {
        std::fs::write(exe, "#!/bin/sh\nexit 0\n").unwrap();
    }

    async fn send(
        app: &axum::Router,
        method: &str,
        uri: &str,
        peer: ConnectionPeer,
        bearer: Option<&str>,
        body: String,
    ) -> (StatusCode, Value) {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json");
        if let Some(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let mut request = request.body(Body::from(body)).unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn holding(exe: Option<&PathBuf>, restarting: bool) -> ReplacedBinary {
        ReplacedBinary {
            held: exe.map(|exe| HeldReport {
                id: 1,
                report: ReplacedBinaryReport {
                    schema_version: u32::MAX,
                    app_version: "9.9.9".into(),
                    build_version: "new-build".into(),
                    exe: exe.clone(),
                },
                file: runnable_file_now(exe).unwrap_or_default(),
            }),
            restarting,
            restart_failure: Some(STALE.into()),
            ..Default::default()
        }
    }

    const STALE: &str = "exit status: 9";

    #[tokio::test]
    #[serial_test::serial]
    async fn report_is_local_only_validated_and_surfaced_by_about() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let bins = tempfile::tempdir().unwrap();
        let good = file_with_mode(bins.path(), "aoe-new", 0o755);
        let other = file_with_mode(bins.path(), "aoe-other", 0o755);
        let no_exec = file_with_mode(bins.path(), "aoe-no-exec", 0o644);
        let current = crate::migrations::current_schema_version();
        let state = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            Some("token".into()),
        );
        let app = crate::server::test_support::build_router_for_test(state.clone());
        let local = ConnectionPeer::UnixOwner {
            uid: nix::unistd::geteuid().as_raw(),
        };
        let remote = ConnectionPeer::Tcp(([127, 0, 0, 1], 1234).into());
        let report = |schema: u32, exe: &Path| {
            json!({"schema_version": schema, "app_version": "9.9.9", "build_version": "new-build",
                   "exe": exe})
            .to_string()
        };
        let newer = |exe: &Path| report(current + 1, exe);
        let post = |peer, bearer, body| {
            send(
                &app,
                "POST",
                "/api/daemon/replaced-binary",
                peer,
                bearer,
                body,
            )
        };
        let about = || send(&app, "GET", "/api/about", local, None, String::new());

        let rejected = [
            (remote, Some("token"), newer(&good), 403),
            (local, None, report(current, &good), 409),
            (local, None, newer(Path::new("aoe")), 409),
            (local, None, newer(bins.path()), 409),
            (local, None, newer(&no_exec), 409),
            (local, None, r#"{"schema_version":"x"}"#.into(), 422),
        ];
        for (peer, bearer, body, expected) in rejected {
            let (status, _) = post(peer, bearer, body.clone()).await;
            assert_eq!(status.as_u16(), expected, "{body}");
        }
        assert_eq!(about().await.1["replaced_binary"], Value::Null);

        let (status, _) = post(local, None, newer(&other)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let first = about().await.1["replaced_binary"]["report_id"].as_u64();
        state.replaced_binary.lock().unwrap().restart_failure = Some(STALE.into());
        post(local, None, newer(&good)).await;
        assert_eq!(
            about().await.1["replaced_binary"],
            json!({
                "report_id": first.unwrap() + 1,
                "exe": good,
                "app_version": "9.9.9",
                "build_version": "new-build",
                "schema_version": current + 1,
                "daemon_build_version": crate::build_info::build_version(),
                "daemon_schema_version": current,
                "can_restart": false,
                "restarting": false,
                "restart_failure": null,
            })
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn report_ids_start_from_the_clock_and_change_only_for_another_binary_or_file() {
        let _home = crate::session::test_support::isolate_app_dir();
        let bins = tempfile::tempdir().unwrap();
        let good = file_with_mode(bins.path(), "aoe-new", 0o755);
        let other = file_with_mode(bins.path(), "aoe-other", 0o755);
        let before = crate::util::now_ms();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let local = Principal::LocalPeer { uid: 0 };
        let mut ids = Vec::new();
        for (exe, rebuilt) in [
            (&good, false),
            (&good, false),
            (&other, false),
            (&other, true),
        ] {
            if rebuilt {
                rebuild(exe);
            }
            let report = ReplacedBinaryReport {
                schema_version: u32::MAX,
                app_version: "9.9.9".into(),
                build_version: "new-build".into(),
                exe: exe.clone(),
            };
            let response =
                report_replaced_binary(Some(Extension(local)), State(state.clone()), Json(report));
            assert_eq!(response.await.status(), StatusCode::NO_CONTENT);
            ids.push(lock(&state).held.as_ref().map(|held| held.id));
        }
        let first = ids[0].unwrap();
        assert!(first > before, "ids start from the clock");
        assert_eq!(ids, [first, first, first + 1, first + 2].map(Some));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn can_restart_needs_an_idle_replayable_launch_of_a_runnable_binary_on_a_writable_daemon()
    {
        let _home = crate::session::test_support::isolate_app_dir();
        let bins = tempfile::tempdir().unwrap();
        let exe = file_with_mode(bins.path(), "aoe-new", 0o755);
        let gone = bins.path().join("aoe-gone");
        let rebuilt = file_with_mode(bins.path(), "aoe-rebuilt", 0o755);
        for (read_only, replayable, restarting, exe, can_restart) in [
            (false, true, false, &exe, true),
            (true, true, false, &exe, false),
            (false, false, false, &exe, false),
            (false, true, true, &exe, false),
            (false, true, false, &gone, false),
            (false, true, false, &rebuilt, false),
        ] {
            let state =
                crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                    state.read_only = read_only
                });
            *state.replaced_binary.lock().unwrap() = holding(Some(exe), restarting);
            if exe == &rebuilt {
                rebuild(exe);
            }
            let status = status_with(&state, move || replayable).await.unwrap();
            assert_eq!(
                (status.can_restart, status.exe.is_some()),
                (can_restart, !read_only),
                "{read_only} {replayable} {restarting} {exe:?}"
            );
        }
    }

    #[test]
    fn restart_command_runs_serve_restart_with_null_stdio_and_without_the_daemon_instance_env() {
        let bins = tempfile::tempdir().unwrap();
        let out = bins.path().join("out");
        let exe = file_with_mode(bins.path(), "aoe-new", 0o755);
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\n\
                 if [ /dev/fd/1 -ef /dev/null ] && [ /dev/fd/2 -ef /dev/null ]; then s=null; else s=open; fi\n\
                 echo \"$s $*\" > '{}'\n",
                out.display()
            ),
        )
        .unwrap();

        let mut command = crate::cli::serve::restart_command(&exe);
        assert!(command
            .get_envs()
            .any(|(key, value)| key == "AOE_SERVE_INSTANCE_ID" && value.is_none()));
        assert!(command.status().unwrap().success());
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "null serve --restart\n"
        );
    }

    /// `exit: None` makes the spawn fail.
    async fn restart(
        state: &Arc<AppState>,
        id: u64,
        replayable: bool,
        exit: Option<i32>,
        on_spawn: impl FnOnce() + Send + 'static,
    ) -> ((u16, String), Vec<PathBuf>) {
        let spawned = Arc::new(Mutex::new(Vec::new()));
        let record = spawned.clone();
        let spawn = move |exe: &Path| {
            record.lock().unwrap().push(exe.to_path_buf());
            on_spawn();
            let code = exit.ok_or_else(|| std::io::Error::other("spawn failed"))?;
            let exit = format!("exit {code}");
            tokio::process::Command::new("sh")
                .args(["-c", &exit])
                .spawn()
        };
        let (response, watch) = restart_with(state.clone(), id, move || replayable, spawn).await;
        if let Some(watch) = watch {
            watch.await.unwrap();
        }
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), 1 << 16).await;
        let body: Value = serde_json::from_slice(&body.unwrap()).unwrap();
        let error = body["error"].as_str().unwrap_or("").to_string();
        let spawned = spawned.lock().unwrap().clone();
        ((status, error), spawned)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_refuses_unless_the_displayed_report_is_idle_replayable_and_runnable() {
        let _home = crate::session::test_support::isolate_app_dir();
        let bins = tempfile::tempdir().unwrap();
        let exe = file_with_mode(bins.path(), "aoe-new", 0o755);
        let gone = bins.path().join("aoe-gone");
        let rebuilt = file_with_mode(bins.path(), "aoe-rebuilt", 0o755);
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let (have, lost, busy) = (Some(&exe), Some(&gone), "daemon_restart_unavailable");
        for (held, restarting, id, replayable, error) in [
            (None, false, 1, true, busy),
            (have, true, 1, true, busy),
            (have, false, 2, true, "report_changed"),
            (have, false, 1, false, busy),
            (lost, false, 1, true, busy),
            (Some(&rebuilt), false, 1, true, "report_changed"),
        ] {
            *state.replaced_binary.lock().unwrap() = holding(held, restarting);
            if held == Some(&rebuilt) {
                rebuild(&rebuilt);
            }
            let answer = restart(&state, id, replayable, Some(0), || {}).await;
            assert_eq!(answer, ((409, error.into()), Vec::new()), "{held:?}");
            let binary = state.replaced_binary.lock().unwrap();
            assert_eq!(
                (binary.held.is_some(), binary.restarting),
                (held == have, restarting)
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_spawns_the_reported_binary_and_records_a_refused_exit_against_its_report() {
        let _home = crate::session::test_support::isolate_app_dir();
        let bins = tempfile::tempdir().unwrap();
        let exe = file_with_mode(bins.path(), "aoe-new", 0o755);
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let (failed, refused) = ("daemon_restart_failed", Some("exit status: 3"));
        for (exit, replaced, answer, failure) in [
            (None, false, (500, failed), Some(STALE)),
            (Some(0), false, (202, ""), None),
            (Some(3), false, (202, ""), refused),
            (Some(3), true, (202, ""), None),
        ] {
            *state.replaced_binary.lock().unwrap() = holding(Some(&exe), false);
            let reported = state.clone();
            let on_spawn = move || {
                if replaced {
                    reported
                        .replaced_binary
                        .lock()
                        .unwrap()
                        .held
                        .as_mut()
                        .unwrap()
                        .id = 2;
                }
            };
            let (status, spawned) = restart(&state, 1, true, exit, on_spawn).await;
            assert_eq!(
                (status, spawned),
                ((answer.0, answer.1.into()), vec![exe.clone()])
            );
            let binary = state.replaced_binary.lock().unwrap();
            let after = (binary.held.is_some(), binary.restarting);
            assert_eq!(
                (after, binary.restart_failure.as_deref()),
                ((true, false), failure)
            );
        }
    }
}
