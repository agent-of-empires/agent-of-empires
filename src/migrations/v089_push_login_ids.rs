//! Migration v089: `push.subscriptions.json` no longer holds the login id that registered each
//! device, which is the value of its login cookie.

use anyhow::Result;
use tracing::{info, warn};

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &std::path::Path) -> Result<()> {
    let path = app_dir.join("push.subscriptions.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        // Push starts empty without a readable file, which is not worth blocking boot over.
        Err(error) => {
            warn!(target: "migrations.v089", %error, "cannot read the push subscriptions");
            return Ok(());
        }
    };
    let Ok(mut rows) = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes) else {
        warn!(target: "migrations.v089", "the push subscriptions file is damaged");
        return Ok(());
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
    fn login_ids_are_erased_and_a_missing_or_damaged_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("push.subscriptions.json");
        run_in(dir.path()).unwrap();
        assert!(!path.exists());

        std::fs::write(&path, r#"[{"login_session": "example-id""#).unwrap();
        let damaged = std::fs::read(&path).unwrap();
        run_in(dir.path()).unwrap();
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
}
