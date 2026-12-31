//! A granted suggestion provider for tests.

pub const PROVIDER: &str = "acme.gh";

const MANIFEST: &str = r#"
id = "acme.gh"
name = "GitHub"
version = "1.0.0"
api_version = 23
capabilities = ["runtime.worker"]

[runtime]
kind = "command"
system = true
command = ["sleep", "600"]

[suggestions]

[[suggestions.sources]]
criterion = "assigned"
label = "Assigned"
variables = ["number"]
"#;

/// Installs and grants the fixture provider in the isolated app dir.
pub fn register_provider() -> crate::plugin::ReloadRegistryOnDrop {
    let dir = crate::plugin::plugins_dir().unwrap().join(PROVIDER);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("aoe-plugin.toml"), MANIFEST).unwrap();
    crate::session::update_config(|config| {
        config.plugins.insert(
            PROVIDER.to_string(),
            crate::session::PluginConfig {
                grant: Some(crate::session::CapabilityGrant {
                    manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(MANIFEST.as_bytes()),
                    capabilities: vec!["runtime.worker".to_string()],
                    env_policy: None,
                    run_files: Default::default(),
                    takeover_policy: None,
                    adapter_digests: Default::default(),
                    granted_at: crate::time::Timestamp::now(),
                }),
                ..crate::session::PluginConfig::default()
            },
        );
    })
    .unwrap();
    let reload = crate::plugin::ReloadRegistryOnDrop;
    crate::plugin::reload_registry();
    reload
}
