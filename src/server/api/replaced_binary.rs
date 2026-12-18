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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplacedBinaryReport {
    pub schema_version: u32,
    pub app_version: String,
    pub build_version: String,
    pub exe: PathBuf,
}

#[derive(Serialize)]
pub struct ReplacedBinaryStatus {
    pub app_version: String,
    pub build_version: String,
    pub schema_version: u32,
    pub daemon_build_version: String,
    pub daemon_schema_version: u32,
    pub can_restart: bool,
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
    let exe = report.exe.clone();
    let runnable = newer && is_runnable_file(exe).await;
    if !runnable {
        return api_error(
            StatusCode::CONFLICT,
            "replaced_binary_rejected",
            "The reported binary is not a newer, absolute path to an executable file",
        );
    }
    *held(&state) = Some(report);
    StatusCode::NO_CONTENT.into_response()
}

pub async fn restart_daemon(
    _guard: ElevatedMutationGuard,
    State(state): State<Arc<AppState>>,
) -> Response {
    // Detached from the request, so a client that hangs up cannot drop the taken report.
    tokio::spawn(async move {
        restart_with(
            &state,
            || crate::cli::serve::launch_is_replayable(std::process::id()),
            crate::cli::serve::spawn_restart,
        )
        .await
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
    let report = held(state).clone()?;
    let can_restart = !state.read_only
        && is_runnable_file(report.exe.clone()).await
        && tokio::task::spawn_blocking(replayable)
            .await
            .unwrap_or(false);
    Some(ReplacedBinaryStatus {
        app_version: report.app_version,
        build_version: report.build_version,
        schema_version: report.schema_version,
        daemon_build_version: crate::build_info::build_version().to_string(),
        daemon_schema_version: crate::migrations::current_schema_version(),
        can_restart,
    })
}

pub(crate) async fn restart_with(
    state: &AppState,
    can_restart: impl FnOnce() -> bool + Send + 'static,
    spawn: impl FnOnce(&Path) -> std::io::Result<()> + Send + 'static,
) -> Response {
    let unavailable = |message: &str| {
        api_error(
            StatusCode::CONFLICT,
            "daemon_restart_unavailable",
            message.to_string(),
        )
    };
    let Some(report) = held(state).take() else {
        return unavailable("No replaced binary has been reported");
    };
    if !tokio::task::spawn_blocking(can_restart)
        .await
        .unwrap_or(false)
    {
        held(state).get_or_insert(report);
        return unavailable("This Daemon was not started by aoe, so it cannot restart itself");
    }
    if !is_runnable_file(report.exe.clone()).await {
        return unavailable("The reported binary is no longer an executable file");
    }
    let exe = report.exe.clone();
    let spawned = tokio::task::spawn_blocking(move || spawn(&exe))
        .await
        .map_err(std::io::Error::other)
        .and_then(std::convert::identity);
    match spawned {
        Ok(()) => (StatusCode::ACCEPTED, Json(serde_json::json!({}))).into_response(),
        Err(e) => {
            tracing::warn!(
                target: "http.api.replaced_binary",
                "Restart through {} failed: {e}",
                report.exe.display()
            );
            held(state).get_or_insert(report);
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "daemon_restart_failed",
                e.to_string(),
            )
        }
    }
}

fn held(state: &AppState) -> std::sync::MutexGuard<'_, Option<ReplacedBinaryReport>> {
    state
        .replaced_binary
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn is_runnable_file(exe: PathBuf) -> bool {
    use std::os::unix::fs::PermissionsExt;
    tokio::task::spawn_blocking(move || {
        exe.is_absolute()
            && std::fs::metadata(&exe)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
    .await
    .unwrap_or(false)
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

    fn report_of(exe: &Path) -> ReplacedBinaryReport {
        ReplacedBinaryReport {
            schema_version: u32::MAX,
            app_version: "9.9.9".into(),
            build_version: "new-build".into(),
            exe: exe.to_path_buf(),
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn report_is_local_only_validated_and_surfaced_by_about() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let bins = tempfile::tempdir().unwrap();
        let good = file_with_mode(bins.path(), "aoe-new", 0o755);
        let no_exec = file_with_mode(bins.path(), "aoe-no-exec", 0o644);
        let current = crate::migrations::current_schema_version();
        let state = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            Some("token".into()),
        );
        let app = crate::server::test_support::build_router_for_test(state);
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

        let (status, _) = post(local, None, newer(&good)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            about().await.1["replaced_binary"],
            json!({
                "app_version": "9.9.9",
                "build_version": "new-build",
                "schema_version": current + 1,
                "daemon_build_version": crate::build_info::build_version(),
                "daemon_schema_version": current,
                "can_restart": false,
            })
        );
    }

    #[tokio::test]
    async fn can_restart_needs_a_replayable_launch_of_a_runnable_binary_on_a_writable_daemon() {
        let _home = crate::session::test_support::isolate_app_dir();
        let bins = tempfile::tempdir().unwrap();
        let exe = file_with_mode(bins.path(), "aoe-new", 0o755);
        let gone = bins.path().join("aoe-gone");
        for (read_only, replayable, exe, can_restart) in [
            (false, true, &exe, true),
            (true, true, &exe, false),
            (false, false, &exe, false),
            (false, true, &gone, false),
        ] {
            let state =
                crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                    state.read_only = read_only
                });
            *state.replaced_binary.lock().unwrap() = Some(report_of(exe));
            let status = status_with(&state, move || replayable).await.unwrap();
            assert_eq!(
                status.can_restart, can_restart,
                "{read_only} {replayable} {exe:?}"
            );
        }
    }

    #[test]
    fn restart_command_runs_serve_restart_with_null_stdio_and_without_the_daemon_instance_env() {
        let bins = tempfile::tempdir().unwrap();
        let out = bins.path().join("out");
        let exe = bins.path().join("aoe-new");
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
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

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

    #[tokio::test]
    async fn restart_needs_a_held_replayable_report_and_a_successful_spawn() {
        let _home = crate::session::test_support::isolate_app_dir();
        let bins = tempfile::tempdir().unwrap();
        let exe = file_with_mode(bins.path(), "aoe-new", 0o755);
        let gone = bins.path().join("aoe-gone");
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let unavailable = (409, "daemon_restart_unavailable");
        // (held report, replayable, spawn fails, answer, spawns, report held after)
        let cases = [
            (None, true, false, unavailable, 0, false),
            (Some(&exe), false, false, unavailable, 0, true),
            (Some(&gone), true, false, unavailable, 0, false),
            (
                Some(&exe),
                true,
                true,
                (500, "daemon_restart_failed"),
                1,
                true,
            ),
            (Some(&exe), true, false, (202, ""), 1, false),
        ];
        for (held_exe, replayable, fail, answer, spawns, held_after) in cases {
            *state.replaced_binary.lock().unwrap() = held_exe.map(|exe| report_of(exe));
            let spawned = Arc::new(Mutex::new(Vec::new()));
            let spawn = {
                let spawned = spawned.clone();
                move |exe: &Path| {
                    spawned.lock().unwrap().push(exe.to_path_buf());
                    match fail {
                        true => Err(std::io::Error::other("spawn failed")),
                        false => Ok(()),
                    }
                }
            };
            let response = restart_with(&state, move || replayable, spawn).await;
            let status = response.status().as_u16();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                (status, body["error"].as_str().unwrap_or("")),
                answer,
                "{held_exe:?}"
            );
            assert_eq!(*spawned.lock().unwrap(), vec![exe.clone(); spawns]);
            assert_eq!(state.replaced_binary.lock().unwrap().is_some(), held_after);
        }
    }
}
