use super::shim_node;
use std::path::PathBuf;

/// Node shim used by the managed consumer suites.
pub fn shim_path() -> PathBuf {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = if root.ends_with("aoe-core") {
        root.parent().unwrap()
    } else {
        root
    };
    root.join("acp-worker").join("test-shim").join("shim.mjs")
}

/// Reports missing Node/shim dependencies before isolated setup.
pub fn shim_ready() -> Result<(), String> {
    shim_node()?;
    let shim = shim_path();
    if !shim.exists() {
        return Err(format!("shim missing at {}", shim.display()));
    }
    let node_modules = shim.parent().unwrap().join("node_modules");
    if !node_modules.exists() {
        return Err(
            "shim deps not installed; run `cd acp-worker/test-shim && npm ci` first".into(),
        );
    }
    Ok(())
}
