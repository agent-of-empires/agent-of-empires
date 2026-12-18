//! The Daemon's record of a newer aoe binary that replaced it, and the restart through that binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Extension, Json, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::server::principal::Principal;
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
    _principal: Option<Extension<Principal>>,
    State(_state): State<Arc<AppState>>,
    Json(_report): Json<ReplacedBinaryReport>,
) -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}

pub async fn restart_daemon(State(state): State<Arc<AppState>>) -> Response {
    restart_with(
        &state,
        || false,
        |exe| crate::cli::serve::restart_command(exe).spawn().map(drop),
    )
    .await
}

pub(crate) async fn restart_with(
    state: &AppState,
    _can_restart: impl FnOnce() -> bool + Send + 'static,
    _spawn: impl FnOnce(&Path) -> std::io::Result<()> + Send + 'static,
) -> Response {
    let _held = state.replaced_binary.is_poisoned();
    StatusCode::NOT_IMPLEMENTED.into_response()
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
        let about = |peer| send(&app, "GET", "/api/about", peer, None, String::new());

        let rejected = [
            (
                "token holder",
                remote,
                Some("token"),
                report(current + 1, &good),
                403,
            ),
            ("schema not newer", local, None, report(current, &good), 409),
            (
                "relative path",
                local,
                None,
                report(current + 1, Path::new("aoe")),
                409,
            ),
            (
                "directory",
                local,
                None,
                report(current + 1, bins.path()),
                409,
            ),
            (
                "no exec bit",
                local,
                None,
                report(current + 1, &no_exec),
                409,
            ),
            (
                "wrong type",
                local,
                None,
                r#"{"schema_version":"x"}"#.into(),
                422,
            ),
        ];
        for (name, peer, bearer, body, expected) in rejected {
            let (status, _) = send(
                &app,
                "POST",
                "/api/daemon/replaced-binary",
                peer,
                bearer,
                body,
            )
            .await;
            assert_eq!(status.as_u16(), expected, "{name}");
            assert_eq!(
                about(local).await.1["replaced_binary"],
                Value::Null,
                "{name}"
            );
        }

        let (status, _) = send(
            &app,
            "POST",
            "/api/daemon/replaced-binary",
            local,
            None,
            report(current + 1, &good),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            about(local).await.1["replaced_binary"],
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

    #[test]
    fn restart_command_runs_serve_restart_detached_from_the_daemon_instance() {
        let command = crate::cli::serve::restart_command(Path::new("/opt/aoe-new"));
        assert_eq!(command.get_program(), "/opt/aoe-new");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["serve", "--restart"]
        );
        assert!(command
            .get_envs()
            .any(|(key, value)| key == "AOE_SERVE_INSTANCE_ID" && value.is_none()));
    }

    #[tokio::test]
    async fn restart_needs_a_held_replayable_report_and_a_successful_spawn() {
        let bins = tempfile::tempdir().unwrap();
        let exe = file_with_mode(bins.path(), "aoe-new", 0o755);
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let hold = |exe: &Path| {
            *state.replaced_binary.lock().unwrap() = Some(ReplacedBinaryReport {
                schema_version: u32::MAX,
                app_version: "9.9.9".into(),
                build_version: "new-build".into(),
                exe: exe.to_path_buf(),
            });
        };
        let spawned = Arc::new(Mutex::new(Vec::new()));
        let restart = |can_restart: bool, fail: bool| {
            let spawned = spawned.clone();
            restart_with(
                &state,
                move || can_restart,
                move |exe| {
                    spawned.lock().unwrap().push(exe.to_path_buf());
                    if fail {
                        Err(std::io::Error::other("spawn failed"))
                    } else {
                        Ok(())
                    }
                },
            )
        };

        assert_eq!(restart(true, false).await.status(), StatusCode::CONFLICT);
        hold(&exe);
        assert_eq!(restart(false, false).await.status(), StatusCode::CONFLICT);
        assert!(state.replaced_binary.lock().unwrap().is_some());
        assert_eq!(
            restart(true, true).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(state.replaced_binary.lock().unwrap().is_some());
        spawned.lock().unwrap().clear();

        assert_eq!(restart(true, false).await.status(), StatusCode::ACCEPTED);
        assert_eq!(*spawned.lock().unwrap(), [exe.clone()]);
        assert_eq!(restart(true, false).await.status(), StatusCode::CONFLICT);

        hold(&exe);
        std::fs::remove_file(&exe).unwrap();
        spawned.lock().unwrap().clear();
        assert_eq!(restart(true, false).await.status(), StatusCode::CONFLICT);
        assert!(spawned.lock().unwrap().is_empty());
    }
}
