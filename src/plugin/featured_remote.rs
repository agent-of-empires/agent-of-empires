//! The signed featured list, which carries pins and withdrawals to a build after its release.
//! Published by `.github/workflows/featured-index.yml`; see docs/development/releases.md.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use p256::ecdsa::{signature::Verifier as _, Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey as _;
use serde::Deserialize;

/// Keys whose signature this build accepts, as PEM. To rotate, ship the new key next to
/// the old one before the workflow signs with it. The workflow reads this file too.
const PUBLIC_KEYS: &[&str] = &["-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEzg+0WBv/5cFr0oP9QhpOg6z6omZz
EDuWyaeWLl6maRgVb0sCy1yBQgd8BPLs+ORiUqWHWcVB4po8ZDpnEJSPgg==
-----END PUBLIC KEY-----
"];

const ASSET: &str = "featured-index-v1.json";
const RELEASE_URL: &str =
    "https://github.com/agent-of-empires/agent-of-empires/releases/download/featured-index";
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BYTES: usize = 1024 * 1024;

/// One file, because replacing two release assets is not atomic.
#[derive(Deserialize)]
struct Envelope {
    payload: String,
    signature: String,
}

/// Unknown fields are ignored, so a later list stays readable to this build.
#[derive(Debug, Deserialize)]
pub(super) struct SignedList {
    /// Commit count of `main` when the list was published. A lower one is older.
    pub serial: u64,
    pub plugins: BTreeMap<String, ListedPlugin>,
    #[serde(skip)]
    verified_payload_fingerprint: Option<String>,
}

impl SignedList {
    pub(super) fn verified_payload_fingerprint(&self) -> Result<&str> {
        self.verified_payload_fingerprint
            .as_deref()
            .context("signed featured list has no verified payload; refresh the featured list and review the candidate again")
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ListedPlugin {
    pub source: String,
    pub versions: BTreeMap<String, String>,
    #[serde(default)]
    pub revoked: BTreeSet<String>,
}

fn verify(keys: &[&str], bytes: &[u8]) -> Result<SignedList> {
    let envelope: Envelope = serde_json::from_slice(bytes).context("reading its envelope")?;
    let payload = BASE64
        .decode(envelope.payload)
        .context("decoding its payload")?;
    let signature = BASE64
        .decode(envelope.signature)
        .context("decoding its signature")?;
    let signature = Signature::from_der(&signature).context("reading its signature")?;
    let trusted = keys
        .iter()
        .filter_map(|pem| VerifyingKey::from_public_key_pem(pem).ok())
        .any(|key| key.verify(&payload, &signature).is_ok());
    if !trusted {
        bail!("its signature matches no key this build trusts");
    }
    let mut list: SignedList = serde_json::from_slice(&payload).context("reading its payload")?;
    list.verified_payload_fingerprint = Some(aoe_plugin_api::PluginManifest::hash_bytes(&payload));
    Ok(list)
}

fn cache_path() -> Result<PathBuf> {
    Ok(crate::session::get_app_dir()?.join("featured-index.json"))
}

/// The stored list, verified on every read because the user can write the file.
fn read(keys: &[&str], path: &Path) -> Option<SignedList> {
    let bytes = std::fs::read(path).ok()?;
    verify(keys, &bytes)
        .inspect_err(|e| {
            tracing::warn!(target: "plugin.install", "ignoring the stored featured list: {e:#}");
        })
        .ok()
}

pub(super) fn cached() -> Option<SignedList> {
    let path = cache_path().ok()?;
    #[cfg(test)]
    if test_support::trusts(&path) {
        return read(&[test_support::TEST_KEY], &path);
    }
    read(PUBLIC_KEYS, &path)
}

/// Publication takes the config locks first, then excludes cache acceptance until it settles.
pub(super) fn lock_cached() -> Result<std::fs::File> {
    cache_lock(&cache_path()?)
}

fn cache_lock(path: &Path) -> Result<std::fs::File> {
    let lock = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path.with_extension("lock"))?;
    // Not waited for: a stopped holder would hang an install, and the next refresh tries again.
    lock.try_lock()
        .context("another aoe process is using the featured list")?;
    Ok(lock)
}

/// Which list `FeaturedIndex::load` merges now; `None` while only the built-in one applies.
pub fn cached_serial() -> Option<u64> {
    cached().map(|list| list.serial)
}

static STORED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Resolves when this process stored a newer list. For its one follower.
pub async fn stored() {
    STORED.notified().await;
}

/// How often a follower looks for a list or a plugin that another process stored.
pub const FOLLOW_INTERVAL: Duration = Duration::from_secs(60);

/// Reloads the registry when the stored list is not the one `applied` names. Any aoe process
/// may have stored it, also before this one loaded its registry, so start with `None`.
/// While the config cannot be read, only the withdrawals apply, and the reload stays due.
/// Without a due list it finishes a cleanup of terminal views that is still due, whoever ran it.
/// Returns whether a list was due. The caller then reconciles its workers, even when another
/// reload already took the withdrawn plugin out of the registry.
pub async fn apply_stored(applied: &mut Option<u64>) -> bool {
    let stored = cached_serial();
    if stored == *applied {
        _ = tokio::task::spawn_blocking(super::page_terminal::retry_due_cleanup).await;
        return false;
    }
    let reloaded = reload().await.is_some();
    if reloaded {
        *applied = stored;
    }
    // Here, because a read-only Daemon and a TUI have no worker host to stop the views.
    _ = tokio::task::spawn_blocking(move || {
        if !reloaded {
            super::withdraw_from_registry();
        }
        super::page_terminal::stop_undeclared();
    })
    .await;
    true
}

pub(super) async fn reload() -> Option<Arc<super::PluginRegistry>> {
    match tokio::task::spawn_blocking(super::reload_registry_if_config_reads).await {
        Ok(Ok(registry)) => Some(registry),
        Ok(Err(e)) => {
            tracing::warn!(target: "plugin.host", "the plugins are not reloaded until the config is readable: {e:#}");
            None
        }
        Err(e) => {
            tracing::warn!(target: "plugin.host", "reloading the plugins failed: {e}");
            None
        }
    }
}

/// Keeps a running TUI on the list its Daemon stores, and on the plugins it installs for it.
pub async fn follow_stored() {
    let mut applied = None;
    let mut installed = super::lockfile::Lockfile::modified();
    loop {
        tokio::select! {
            _ = stored() => {}
            _ = tokio::time::sleep(FOLLOW_INTERVAL) => {}
        }
        let now = super::lockfile::Lockfile::modified();
        if apply_stored(&mut applied).await || (now != installed && reload().await.is_some()) {
            installed = now;
        }
    }
}

fn store(keys: &[&str], path: &Path, bytes: &[u8]) -> Result<()> {
    let fetched = verify(keys, bytes)?;
    // The Daemon, a CLI store and final plugin publication share this acceptance boundary.
    let _lock = cache_lock(path)?;
    if let Some(current) = read(keys, path) {
        if fetched.serial < current.serial {
            bail!(
                "it is older ({}) than the stored one ({})",
                fetched.serial,
                current.serial
            );
        }
        if fetched.serial == current.serial {
            return Ok(());
        }
    }
    crate::session::atomic_write(path, bytes)?;
    STORED.notify_one();
    Ok(())
}

/// Fetch the newest list. Best effort: on any failure the lists already on this host stay
/// in use.
pub async fn refresh() {
    let base = match std::env::var("AOE_UPDATE_API_BASE") {
        Ok(base) => base,
        // Keeps the test suites, which run debug builds, off the network.
        Err(_) if cfg!(debug_assertions) => return,
        Err(_) => RELEASE_URL.to_string(),
    };
    let refreshed = async { store(PUBLIC_KEYS, &cache_path()?, &download(&base).await?) }.await;
    if let Err(e) = refreshed {
        tracing::warn!(target: "plugin.install", "could not refresh the featured list: {e:#}");
    }
}

async fn download(base: &str) -> Result<Vec<u8>> {
    let mut response = reqwest::Client::builder()
        .user_agent(crate::github::DEFAULT_USER_AGENT)
        .timeout(TIMEOUT)
        .build()?
        .get(format!("{base}/{ASSET}"))
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > MAX_BYTES {
            bail!("it is larger than {MAX_BYTES} bytes");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    use p256::ecdsa::{signature::Signer as _, SigningKey};

    /// The public half of the throwaway key `[7; 32]`; never trusted by a production build.
    pub(crate) const TEST_KEY: &str = "-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEHhhTL9R1TALzBB2cdc6zO4P/2BrH
zk/ogsyxyYvFiW6kbDEcTi/0DdlqNlPm5FRF0y3+SG7O11x6kMahiIHAow==
-----END PUBLIC KEY-----
";

    static TRUSTED_CACHE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

    pub(super) fn trusts(path: &Path) -> bool {
        TRUSTED_CACHE.lock().unwrap().as_deref() == Some(path)
    }

    pub(crate) struct Cache {
        path: PathBuf,
    }

    impl Cache {
        pub(crate) fn new() -> Self {
            let path = cache_path().unwrap();
            let mut trusted = TRUSTED_CACHE.lock().unwrap();
            assert!(trusted.is_none(), "signed cache fixtures must be isolated");
            *trusted = Some(path.clone());
            Self { path }
        }

        pub(crate) fn store(&self, serial: u64, plugins: serde_json::Value) {
            let payload = serde_json::to_vec(&serde_json::json!({
                "serial": serial,
                "plugins": plugins,
            }))
            .unwrap();
            store(&[TEST_KEY], &self.path, &signed(&payload, 7)).unwrap();
        }
    }

    impl Drop for Cache {
        fn drop(&mut self) {
            *TRUSTED_CACHE.lock().unwrap() = None;
        }
    }

    pub(in crate::plugin) fn verified(payload: &[u8]) -> SignedList {
        verify(&[TEST_KEY], &signed(payload, 7)).unwrap()
    }

    pub(super) fn signed(payload: &[u8], key: u8) -> Vec<u8> {
        let signature: Signature = SigningKey::from_slice(&[key; 32]).unwrap().sign(payload);
        serde_json::to_vec(&serde_json::json!({
            "payload": BASE64.encode(payload),
            "signature": BASE64.encode(signature.to_der()),
        }))
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TEST_KEY;
    use super::*;

    /// `verify` skips a key it cannot parse, and OpenSSL accepts curves it does not.
    #[test]
    fn every_built_in_key_parses() {
        for pem in PUBLIC_KEYS {
            VerifyingKey::from_public_key_pem(pem).unwrap();
        }
    }

    fn signed(serial: u64, key: u8) -> Vec<u8> {
        let payload = format!(r#"{{"serial":{serial},"plugins":{{}}}}"#);
        test_support::signed(payload.as_bytes(), key)
    }

    #[test]
    fn only_a_newer_list_signed_by_a_trusted_key_replaces_the_stored_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.json");
        let serial = || read(&[TEST_KEY], &path).map(|list| list.serial);

        assert!(store(&[TEST_KEY], &path, &signed(5, 8)).is_err());
        assert_eq!(serial(), None, "a list signed by another key is refused");
        store(&[TEST_KEY], &path, &signed(5, 7)).unwrap();
        assert!(store(&[TEST_KEY], &path, &signed(4, 7)).is_err());
        assert!(store(&[TEST_KEY], &path, &signed(6, 8)).is_err());
        assert_eq!(serial(), Some(5));
        store(&[TEST_KEY], &path, &signed(6, 7)).unwrap();
        assert_eq!(serial(), Some(6));

        std::fs::write(&path, signed(9, 8)).unwrap();
        assert_eq!(serial(), None, "the stored file is verified on every read");
        store(&[TEST_KEY], &path, &signed(6, 7)).unwrap();
        assert_eq!(serial(), Some(6), "a damaged file is replaced");
    }

    /// The workflow signs with `openssl dgst -sha256 -sign`, which may produce a high S.
    #[test]
    fn an_openssl_signature_verifies() {
        let envelope = serde_json::json!({
            "payload": BASE64.encode(r#"{"serial":7,"plugins":{},"later_field":true}"#),
            "signature": "MEUCIBIEznYAByHc/bwlcNwq8yGZXeiOwPoE1fUsP/0e69nFAiEA2x6z9KtAkQlMc1HXbBrX6wKu3Z5eEKecrFK/o+WI9LU=",
        });
        let list = verify(&[TEST_KEY], envelope.to_string().as_bytes()).unwrap();
        assert_eq!(list.serial, 7);
    }
}
