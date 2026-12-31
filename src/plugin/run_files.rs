//! The files in a plugin's folder that its manifest tells the host to run. A grant records their
//! digests, so one that changes on disk needs a new approval (#7593).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use aoe_plugin_api::{PluginManifest, RuntimeSpec};

/// Digest by the path the manifest gives.
pub type RunFiles = BTreeMap<String, String>;

pub fn read(dir: &Path, manifest: &PluginManifest) -> Result<RunFiles> {
    let mut files = RunFiles::new();
    for (word, digest) in digests(dir, words(manifest)) {
        let digest = digest.with_context(|| format!("reading {word:?}"))?;
        files.extend(digest.map(|digest| (word, digest)));
    }
    Ok(files)
}

/// What an update replaces: the approved files, also when the installed manifest is damaged and no
/// longer names them, and those it names. An unreadable file differs from any approved one, but
/// fails nothing: the update repairs it.
pub fn read_replaced(
    dir: &Path,
    manifest: Option<&PluginManifest>,
    approved: &RunFiles,
) -> RunFiles {
    let mut paths = manifest.map(words).unwrap_or_default();
    paths.extend(approved.keys().cloned());
    digests(dir, paths)
        .filter_map(|(word, digest)| {
            let digest = digest.unwrap_or_else(|_| Some("unreadable".into()))?;
            Some((word, digest))
        })
        .collect()
}

/// The words that a launch resolves in the plugin's folder. A worker starts there, so its arguments
/// count: `node dist/worker.js` runs the script. What those programs load is not covered.
fn words(manifest: &PluginManifest) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    match &manifest.runtime {
        Some(RuntimeSpec::Command { command, .. }) => {
            let from_path = command.first().is_some_and(|c| super::launch::on_path(c));
            words.extend(command.iter().skip(usize::from(from_path)).cloned());
        }
        Some(RuntimeSpec::ReleaseBinary { asset, bin }) => {
            words.insert(
                super::launch::release_binary_path(asset, &manifest.version, bin.as_deref())
                    .into_owned(),
            );
        }
        None => {}
    }
    // A terminal view starts in the home folder, so only its program is the plugin's.
    words.extend(
        manifest
            .ui
            .iter()
            .filter_map(|ui| ui.terminal.first().cloned()),
    );
    words.extend(
        manifest
            .agent_integrations
            .iter()
            .filter_map(|agent| Some(agent.acp.as_ref()?.proxy.command.clone())),
    );
    words
}

fn digests(
    dir: &Path,
    words: BTreeSet<String>,
) -> impl Iterator<Item = (String, Result<Option<String>>)> + '_ {
    words.into_iter().map(move |word| {
        let digest = digest(dir, &word);
        (word, digest)
    })
}

/// The files that differ between two readings, as shown to the user.
pub fn changed(approved: &RunFiles, now: &RunFiles) -> Vec<String> {
    let paths: BTreeSet<_> = approved.keys().chain(now.keys()).collect();
    paths
        .into_iter()
        .filter(|path| approved.get(*path) != now.get(*path))
        .map(|path| super::agent_integration::display_command(path))
        .collect()
}

fn digest(dir: &Path, word: &str) -> Result<Option<String>> {
    let path = dir.join(word);
    if Path::new(word).is_absolute() || !path.is_file() {
        return Ok(None);
    }
    let root = dir.canonicalize()?;
    if path.canonicalize()?.starts_with(&root) {
        return Ok(Some(PluginManifest::hash_bytes(&std::fs::read(&path)?)));
    }
    // A venv links to the system's Python, whose upgrades are not the plugin's: record where the
    // plugin's last link on the way leads, not the bytes there.
    let (mut at, mut rest, mut left) = (root.clone(), PathBuf::from(word), None);
    while let Some(part) = rest.components().next() {
        let mut tail: PathBuf = rest.components().skip(1).collect();
        let next = at.join(part);
        if part == Component::ParentDir {
            at.pop();
        } else if let Ok(target) = std::fs::read_link(&next) {
            tail = target.components().chain(tail.components()).collect();
            if at.starts_with(&root) {
                left = Some(format!("link:{}", at.join(&tail).display()));
            }
        } else {
            at = next;
        }
        rest = tail;
    }
    Ok(left)
}

/// Refuses to launch from plugin `id` once its files on disk are not the approved ones. The loaded
/// registry may predate the change, so it is reloaded then and every surface shows the plugin inactive.
pub fn check_approved(id: &str) -> Result<()> {
    let config = crate::session::Config::load()?;
    let dir = super::plugins_dir()?.join(id);
    let grant = config.plugins.get(id).and_then(|p| p.grant.as_ref());
    let approved = grant
        .zip(super::install::installed_manifest(id))
        .is_some_and(|(grant, (manifest, hash))| {
            super::registry::grant_covers(grant, &manifest, &hash, &dir)
        });
    if !approved {
        super::reload_registry_if_config_reads()?;
        bail!(
            "plugin {id} is not approved as it is on disk; `aoe plugin update {id}` reinstalls it from \
             its source, and the TUI's plugin manager can approve it as it is"
        );
    }
    Ok(())
}

/// [`check_approved`] for an ACP proxy, whose path was resolved when the registry loaded: it must
/// still be the file the approved manifest names.
pub fn check_approved_proxy(id: &str, command: &str) -> Result<()> {
    check_approved(id)?;
    let dir = super::plugins_dir()?.join(id);
    let manifest = super::install::installed_manifest(id).map(|(manifest, _)| manifest);
    let current = manifest
        .iter()
        .flat_map(|m| &m.agent_integrations)
        .any(|agent| {
            let proxy = agent.acp.as_ref().map(|acp| dir.join(&acp.proxy.command));
            proxy.is_some_and(|path| path.canonicalize().is_ok_and(|p| p == Path::new(command)))
        });
    if !current {
        super::reload_registry_if_config_reads()?;
        bail!(
            "the proxy of plugin {id} was replaced while the session was starting; start it again"
        );
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::plugin::install::{approve_installed, reapprove_consent};
    use crate::session::{update_config, CapabilityGrant, PluginConfig};

    fn manifest(api_version: u32, rest: &str) -> String {
        format!(
            "id = \"acme.tool\"\nname = \"Tool\"\nversion = \"1.0.0\"\n\
             api_version = {api_version}\n{rest}"
        )
    }

    /// The files of the plugin that each kind of declaration runs, worker arguments included.
    #[test]
    fn every_file_the_manifest_runs_counts_and_no_other() {
        use aoe_plugin_api::API_VERSION;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("plugin");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // Launches take `python3` from PATH and a view's arguments from the home folder.
        for name in [
            "bin/worker",
            "worker.py",
            "bin/view",
            "bin/proxy",
            "python3",
            "../outside.py",
        ] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        std::os::unix::fs::symlink("/bin/sh", dir.join("bin/python")).unwrap();
        std::os::unix::fs::symlink("/bin", dir.join("linked")).unwrap();
        let runtime = |body: &str| {
            manifest(
                API_VERSION,
                &format!("capabilities = [\"runtime.worker\"]\n\n[runtime]\n{body}\n"),
            )
        };
        let hash = |name: &str| PluginManifest::hash_bytes(name.as_bytes());
        for (toml, expected) in [
            (
                runtime("kind = \"command\"\ncommand = [\"bin/worker\", \"--flag\", \"/bin/sh\"]"),
                vec![("bin/worker", hash("bin/worker"))],
            ),
            (
                runtime("kind = \"command\"\nsystem = true\ncommand = [\"python3\", \"worker.py\"]"),
                vec![("worker.py", hash("worker.py"))],
            ),
            (
                runtime(
                    "kind = \"command\"\nsystem = true\n\
                     command = [\"python3\", \"../outside.py\", \"bin/../worker.py\"]",
                ),
                vec![("bin/../worker.py", hash("worker.py"))],
            ),
            (
                runtime("kind = \"command\"\ncommand = [\"bin/python\"]"),
                vec![("bin/python", "link:/bin/sh".to_string())],
            ),
            (
                runtime("kind = \"command\"\ncommand = [\"linked/sh\"]"),
                vec![("linked/sh", "link:/bin/sh".to_string())],
            ),
            (
                runtime("kind = \"release-binary\"\nasset = \"tool.tar.gz\"\nbin = \"bin/worker\""),
                vec![("bin/worker", hash("bin/worker"))],
            ),
            (
                manifest(
                    API_VERSION,
                    "capabilities = [\"process.spawn\"]\n\n[[ui]]\nslot = \"page\"\nid = \"board\"\n\
                     title = \"Board\"\nentry = \"board.html\"\nterminal = [\"bin/view\", \"worker.py\"]\n",
                ),
                vec![("bin/view", hash("bin/view"))],
            ),
            (
                manifest(
                    API_VERSION,
                    "capabilities = [\"acp.agent.provide\"]\n\n[[agent_integrations]]\ntool = \"zz\"\n\
                     command = \"zz\"\n\n[agent_integrations.acp]\nid = \"zz\"\ndisplay_name = \"ZZ\"\n\
                     failure_policy = \"refuse\"\n\n[agent_integrations.acp.proxy]\n\
                     command = \"bin/proxy\"\nprotocol_version = 2\nprimitive_schema_version = 3\n",
                ),
                vec![("bin/proxy", hash("bin/proxy"))],
            ),
        ] {
            let manifest = PluginManifest::from_toml_str(&toml).unwrap();
            let expected = expected.into_iter().map(|(path, hash)| (path.into(), hash));
            assert_eq!(read(&dir, &manifest).unwrap(), expected.collect(), "{toml}");
        }
    }

    /// An edit after the registry loaded stops a launch, and only the reviewed bytes are approved.
    #[test]
    #[serial_test::serial]
    fn an_edited_worker_stays_inactive_until_what_was_reviewed_is_approved() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "acme.tool";
        let toml = manifest(
            aoe_plugin_api::API_VERSION,
            "capabilities = [\"runtime.worker\"]\n\n[runtime]\nkind = \"command\"\ncommand = [\"bin/worker\"]\n",
        );
        let dir = crate::plugin::plugins_dir().unwrap().join(id);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), &toml).unwrap();
        let edit = |text: &str| std::fs::write(dir.join("bin/worker"), text).unwrap();
        edit("approved");
        let grant = CapabilityGrant {
            manifest_hash: PluginManifest::hash_bytes(toml.as_bytes()),
            capabilities: vec!["runtime.worker".into()],
            env_policy: None,
            run_files: read(&dir, &PluginManifest::from_toml_str(&toml).unwrap()).unwrap(),
            takeover_policy: None,
            adapter_digests: Default::default(),
            granted_at: crate::time::Timestamp::now(),
        };
        let entry = PluginConfig {
            source: Some("gh:acme/tool".into()),
            grant: Some(grant),
            ..PluginConfig::default()
        };
        update_config(|config| config.plugins.insert(id.into(), entry)).unwrap();
        let active = || crate::plugin::registry().get(id).unwrap().active();
        crate::plugin::reload_registry();
        assert!(active());
        check_approved(id).unwrap();

        edit("edited");
        assert!(check_approved(id).is_err());
        assert!(!active(), "the refusal updates what every surface shows");

        let shown = reapprove_consent(id).unwrap();
        assert_eq!(shown.changed_files, ["bin/worker"]);
        edit("edited again");
        assert!(approve_installed(id, &shown.fingerprint, &shown.adapter_digests).is_err());
        assert!(!active());
        let shown = reapprove_consent(id).unwrap();
        approve_installed(id, &shown.fingerprint, &shown.adapter_digests).unwrap();
        assert!(active());
        check_approved(id).unwrap();
    }
}
