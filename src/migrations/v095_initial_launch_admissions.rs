//! Initialize first-start approvals for released and main histories only.
//! Existing Sessions on those histories have no prior approval evidence.

use anyhow::Result;

pub fn run() -> Result<()> {
    let app = crate::session::get_app_dir()?;
    crate::session::initial_launch::initialize(&app)?;
    tracing::info!(target: "migrations.v095", "Initialized first-start approval journal");
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::session::initial_launch::initialize;

    #[test]
    fn creates_empty_current_journal_without_replacing_existing_bytes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("initial-launch-admissions.json");
        initialize(root.path()).unwrap();
        let initial = std::fs::read(&path).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&initial).unwrap(),
            serde_json::json!({"version": 1, "admissions": {}})
        );
        initialize(root.path()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), initial);
    }

    #[test]
    fn malformed_existing_approval_journal_is_not_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("initial-launch-admissions.json");
        std::fs::write(&path, b"unreadable saved approval").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(initialize(root.path()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"unreadable saved approval");
    }
}
