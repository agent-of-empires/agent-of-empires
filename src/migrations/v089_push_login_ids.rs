//! Migration v089: `push.subscriptions.json` no longer holds the login id that registered each
//! device, which is the value of its login cookie.

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

/// A failure is not worth blocking boot over: each Daemon start and `aoe migrate` run this again.
pub fn run() -> Result<()> {
    if let Err(error) = run_in(&crate::session::get_app_dir()?) {
        warn!(target: "migrations.v089", "cannot erase login ids from the push subscriptions yet: {error:#}");
    }
    Ok(())
}

fn run_in(app_dir: &std::path::Path) -> Result<()> {
    let path = app_dir.join("push.subscriptions.json");
    // A save cut short leaves its whole list here.
    match std::fs::remove_file(path.with_extension("json.tmp")) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).context("cannot remove the unfinished save")
        }
        _ => {}
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("cannot read the file"),
    };
    let Ok(mut rows) = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes) else {
        bail!("the file is damaged");
    };
    let mut erased = 0;
    for row in rows.iter_mut().filter_map(|row| row.as_object_mut()) {
        erased += usize::from(row.remove("login_session").is_some());
    }
    if erased == 0 {
        return Ok(());
    }
    // No backup: it would keep the ids.
    crate::session::atomic_write(&path, &serde_json::to_vec_pretty(&rows)?)?;
    info!(target: "migrations.v089", erased, "erased login ids from the push subscriptions");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_ids_are_erased_and_a_damaged_file_is_left_for_a_later_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("push.subscriptions.json");
        let unfinished = dir.path().join("push.subscriptions.json.tmp");
        std::fs::write(&unfinished, r#"[{"login_session": "example-id"}]"#).unwrap();
        run_in(dir.path()).unwrap();
        assert!(!path.exists() && !unfinished.exists());

        std::fs::write(&path, r#"[{"login_session": "example-id""#).unwrap();
        let damaged = std::fs::read(&path).unwrap();
        run_in(dir.path()).unwrap_err();
        assert_eq!(std::fs::read(&path).unwrap(), damaged);

        let old = r#"[{"endpoint": "https://p/a", "login_session": "example-id"},
                      {"endpoint": "https://p/b", "login": "hash"}]"#;
        std::fs::write(&path, old).unwrap();
        for _ in 0..2 {
            run_in(dir.path()).unwrap();
            let rows: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let want = serde_json::json!([
                {"endpoint": "https://p/a"},
                {"endpoint": "https://p/b", "login": "hash"},
            ]);
            assert_eq!(rows, want);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn a_daemon_start_after_the_upgrade_erases_what_was_left() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(&app).unwrap();
        let path = app.join("push.subscriptions.json");
        crate::migrations::set_version(crate::migrations::CURRENT_VERSION).unwrap();
        let transaction = crate::daemon::lifecycle::Transaction::acquire_blocking_for(
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        let serve = crate::daemon::serve_lock::try_lock_serve()
            .unwrap()
            .unwrap();
        for file in ["damaged", r#"[{"login_session": "example-id"}]"#] {
            std::fs::write(&path, file).unwrap();
            crate::migrations::run_migrations_under_exclusion(None, false, &transaction, &serve)
                .unwrap();
        }
        let left = std::fs::read_to_string(&path).unwrap();
        assert!(!left.contains("example-id"), "{left}");
    }
}
