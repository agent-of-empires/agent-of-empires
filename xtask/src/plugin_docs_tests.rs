use aoe_plugin_api::{PluginManifest, API_VERSION};
use std::path::Path;

pub(super) fn assert_plugin_api_docs(path: &Path) {
    let docs = std::fs::read_to_string(path).expect("read plugin API reference");
    let mut lines = docs.lines();
    let mut first_version = None;
    while let Some(line) = lines.next() {
        if line.trim_end() != "```toml" {
            continue;
        }
        let mut source = String::new();
        let mut closed = false;
        for line in lines.by_ref() {
            if line.trim_end() == "```" {
                closed = true;
                break;
            }
            source.push_str(line);
            source.push('\n');
        }
        assert!(closed, "unclosed documented TOML fence:\n{source}");
        let document: toml::Value = toml::from_str(&source)
            .unwrap_or_else(|error| panic!("invalid documented TOML:\n{source}\n{error}"));
        if ["id", "name", "version", "api_version"]
            .iter()
            .all(|key| document.get(key).is_some())
        {
            let manifest = PluginManifest::from_toml_str(&source)
                .unwrap_or_else(|error| panic!("invalid documented manifest:\n{source}\n{error}"));
            first_version.get_or_insert(manifest.api_version);
        }
    }
    assert_eq!(
        first_version,
        Some(API_VERSION),
        "the first complete manifest must use the current plugin API"
    );
}
