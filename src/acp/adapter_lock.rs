//! Validation and hashing of a plugin adapter's `package.json` and
//! `package-lock.json`, read once from the plugin tree.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const MAX_INPUT_BYTES: u64 = 4 * 1024 * 1024;
const REGISTRY: &str = "https://registry.npmjs.org";

#[derive(Debug, thiserror::Error)]
pub enum AdapterLockError {
    #[error("adapter lock refused: {0}")]
    Mismatch(String),
    #[error("adapter inputs unreadable: {0}")]
    Unreadable(String),
}

pub struct AdapterInputs {
    pub package_json: Vec<u8>,
    pub package_lock: Vec<u8>,
}

fn mismatch<T>(reason: impl Into<String>) -> Result<T, AdapterLockError> {
    Err(AdapterLockError::Mismatch(reason.into()))
}

pub fn inputs_digest(inputs: &AdapterInputs) -> String {
    let mut hasher = Sha256::new();
    for part in [&inputs.package_json, &inputs.package_lock] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Reads both files once. `package_dir` must be relative and every component
/// of the path below `plugin_dir` must be a real directory or regular file.
pub fn read_inputs(
    plugin_dir: &Path,
    package_dir: &str,
) -> Result<AdapterInputs, AdapterLockError> {
    let unreadable = |what: &str| AdapterLockError::Unreadable(what.to_string());
    let mut dir = plugin_dir.to_path_buf();
    for component in Path::new(package_dir).components() {
        let Component::Normal(name) = component else {
            return Err(unreadable("package_dir must be a plain relative path"));
        };
        dir.push(name);
        let meta = std::fs::symlink_metadata(&dir).map_err(|e| unreadable(&e.to_string()))?;
        if !meta.is_dir() {
            return Err(unreadable("package_dir component is not a real directory"));
        }
    }
    let read = |name: &str| -> Result<Vec<u8>, AdapterLockError> {
        let path = dir.join(name);
        let meta =
            std::fs::symlink_metadata(&path).map_err(|e| unreadable(&format!("{name}: {e}")))?;
        if !meta.is_file() || meta.len() > MAX_INPUT_BYTES {
            return Err(unreadable(&format!(
                "{name} is not a regular file within the size cap"
            )));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| unreadable(&format!("{name}: {e}")))?;
        let mut buf = Vec::new();
        file.take(MAX_INPUT_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| unreadable(&format!("{name}: {e}")))?;
        if buf.len() as u64 > MAX_INPUT_BYTES {
            return Err(unreadable(&format!("{name} exceeds the size cap")));
        }
        Ok(buf)
    };
    Ok(AdapterInputs {
        package_json: read("package.json")?,
        package_lock: read("package-lock.json")?,
    })
}

fn parse(bytes: &[u8], what: &str) -> Result<Map<String, Value>, AdapterLockError> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(map)) => Ok(map),
        _ => mismatch(format!("{what} is not a JSON object")),
    }
}

/// The manifest or lock root may only depend on `{upstream: pin}`.
fn check_root(
    root: &Map<String, Value>,
    upstream: &str,
    pin: &str,
    what: &str,
) -> Result<(), AdapterLockError> {
    for key in [
        "workspaces",
        "overrides",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ] {
        if root.contains_key(key) {
            return mismatch(format!("{what} declares {key}"));
        }
    }
    let deps = root.get("dependencies").and_then(Value::as_object);
    match deps {
        Some(d) if d.len() == 1 && d.get(upstream).and_then(Value::as_str) == Some(pin) => Ok(()),
        _ => mismatch(format!(
            "{what} dependencies must be exactly {upstream}@{pin}"
        )),
    }
}

fn package_name_ok(name: &str) -> bool {
    let segment_ok = |s: &str| {
        !s.starts_with(['.', '_'])
            && !s.is_empty()
            && s.chars()
                .all(|c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '.' | '_' | '~'))
    };
    match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, pkg)| segment_ok(scope) && segment_ok(pkg)),
        None => segment_ok(name),
    }
}

/// The innermost package name of a `node_modules/<name>[/node_modules/<name>]*` key.
fn key_package(key: &str) -> Option<&str> {
    let mut last = None;
    for name in key.strip_prefix("node_modules/")?.split("/node_modules/") {
        if !package_name_ok(name) {
            return None;
        }
        last = Some(name);
    }
    last
}

pub fn validate(
    inputs: &AdapterInputs,
    upstream_package: &str,
    upstream_pin: &str,
    binary: &str,
) -> Result<(), AdapterLockError> {
    match semver::Version::parse(upstream_pin) {
        Ok(v) if v.to_string() == upstream_pin => {}
        _ => return mismatch("upstream_pin is not an exact version"),
    }
    check_root(
        &parse(&inputs.package_json, "package.json")?,
        upstream_package,
        upstream_pin,
        "package.json",
    )?;
    let lock = parse(&inputs.package_lock, "package-lock.json")?;
    if !matches!(
        lock.get("lockfileVersion").and_then(Value::as_u64),
        Some(2 | 3)
    ) {
        return mismatch("lockfileVersion must be 2 or 3");
    }
    let Some(packages) = lock.get("packages").and_then(Value::as_object) else {
        return mismatch("lock has no packages");
    };
    let Some(Value::Object(root)) = packages.get("") else {
        return mismatch("lock has no root entry");
    };
    check_root(root, upstream_package, upstream_pin, "lock root")?;

    let target_key = format!("node_modules/{upstream_package}");
    let mut target_ok = false;
    for (key, entry) in packages.iter().filter(|(k, _)| !k.is_empty()) {
        let Some(entry) = entry.as_object() else {
            return mismatch(format!("{key} is not an object"));
        };
        let Some(tail) = key_package(key) else {
            return mismatch(format!("{key} is not a node_modules package path"));
        };
        if entry.contains_key("link") {
            return mismatch(format!("{key} is a link"));
        }
        // An npm alias entry carries the real package `name`; it resolves from that name.
        let name = match entry.get("name").and_then(Value::as_str) {
            None => tail,
            Some(n) if n == tail => tail,
            Some(n) if key != &target_key && package_name_ok(n) => n,
            Some(_) => return mismatch(format!("{key} is an alias")),
        };
        let version = entry
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if semver::Version::parse(version).map_or(true, |v| v.to_string() != version) {
            return mismatch(format!("{key} version is not an exact semver"));
        }
        // npm fetches a bundled entry missing from its parent without an integrity check.
        if entry.contains_key("inBundle") {
            return mismatch(format!("{key} is bundled"));
        }
        let integrity = entry.get("integrity").and_then(Value::as_str);
        if !integrity.is_some_and(|i| i.starts_with("sha512-")) {
            return mismatch(format!("{key} lacks a sha512 integrity"));
        }
        let base = name.rsplit('/').next().unwrap_or(name);
        let expected = format!("{REGISTRY}/{name}/-/{base}-{version}.tgz");
        if entry.get("resolved").and_then(Value::as_str) != Some(expected.as_str()) {
            return mismatch(format!(
                "{key} does not resolve to the npm registry tarball"
            ));
        }
        if key == &target_key {
            let has_bin = match entry.get("bin") {
                Some(Value::Object(bins)) => bins.contains_key(binary),
                Some(Value::String(_)) => tail.rsplit('/').next() == Some(binary),
                _ => false,
            };
            if version != upstream_pin || !has_bin {
                return mismatch(format!(
                    "{key} must be {upstream_pin} and provide bin {binary}"
                ));
            }
            target_ok = true;
        }
    }
    if !target_ok {
        return mismatch(format!("lock has no {target_key} entry"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lock(tweak: impl FnOnce(&mut Value)) -> AdapterInputs {
        let tgz = "https://registry.npmjs.org/up/-/up-1.0.0.tgz";
        let mut v = json!({"lockfileVersion": 3, "packages": {
            "": {"dependencies": {"up": "1.0.0"}},
            "node_modules/up": {"version": "1.0.0", "resolved": tgz, "integrity": "sha512-a", "bin": {"cli": "x.js"}},
            "node_modules/dep": {"version": "2.0.0", "resolved": "https://registry.npmjs.org/dep/-/dep-2.0.0.tgz", "integrity": "sha512-b"}}});
        tweak(&mut v);
        AdapterInputs {
            package_json: br#"{"dependencies": {"up": "1.0.0"}}"#.to_vec(),
            package_lock: serde_json::to_vec(&v).unwrap(),
        }
    }

    #[test]
    fn lock_validation() {
        type Tweak = fn(&mut Value);
        let hostile: [(&str, Tweak); 13] = [
            ("foreign host", |v| {
                v["packages"]["node_modules/dep"]["resolved"] =
                    json!("https://evil.test/dep/-/dep-2.0.0.tgz")
            }),
            ("git url", |v| {
                v["packages"]["node_modules/dep"]["resolved"] =
                    json!("git+ssh://git@github.com/a/dep.git")
            }),
            ("alias resolving to the key package", |v| {
                v["packages"]["node_modules/dep"]["name"] = json!("other")
            }),
            ("alias on a foreign host", |v| {
                let dep = &mut v["packages"]["node_modules/dep"];
                dep["name"] = json!("other");
                dep["resolved"] = json!("https://evil.test/other/-/other-2.0.0.tgz");
            }),
            ("alias target", |v| {
                let up = &mut v["packages"]["node_modules/up"];
                up["name"] = json!("other");
                up["resolved"] = json!("https://registry.npmjs.org/other/-/other-1.0.0.tgz");
            }),
            ("link", |v| {
                v["packages"]["node_modules/dep"] = json!({"link": true, "resolved": "../x"})
            }),
            ("bundled", |v| {
                v["packages"]["node_modules/dep"]["inBundle"] = json!(true)
            }),
            ("missing integrity", |v| {
                v["packages"]["node_modules/dep"]
                    .as_object_mut()
                    .unwrap()
                    .remove("integrity");
            }),
            ("bad pin", |v| {
                v["packages"]["node_modules/up"]["version"] = json!("1.0.1")
            }),
            ("extra root dep", |v| {
                v["packages"][""]["dependencies"]["dep"] = json!("2.0.0")
            }),
            ("traversal version", |v| {
                let dep = &mut v["packages"]["node_modules/dep"];
                dep["version"] = json!("x/../../../other/-/other-1.0.0");
                dep["resolved"] = json!(
                    "https://registry.npmjs.org/dep/-/dep-x/../../../other/-/other-1.0.0.tgz"
                );
            }),
            ("dotdot key", |v| {
                let pkgs = v["packages"].as_object_mut().unwrap();
                let dep = pkgs.remove("node_modules/dep").unwrap();
                pkgs.insert("node_modules/../../x/node_modules/dep".into(), dep);
            }),
            ("missing bin", |v| {
                v["packages"]["node_modules/up"]
                    .as_object_mut()
                    .unwrap()
                    .remove("bin");
            }),
        ];
        assert!(validate(&lock(|_| {}), "up", "1.0.0", "cli").is_ok());
        let alias = lock(|v| {
            let dep = &mut v["packages"]["node_modules/dep"];
            dep["name"] = json!("@scope/other");
            dep["resolved"] = json!("https://registry.npmjs.org/@scope/other/-/other-2.0.0.tgz");
        });
        assert!(validate(&alias, "up", "1.0.0", "cli").is_ok());
        let legacy = lock(|v| {
            let pkgs = v["packages"].as_object_mut().unwrap();
            let mut dep = pkgs.remove("node_modules/dep").unwrap();
            dep["resolved"] = json!("https://registry.npmjs.org/JSONStream/-/JSONStream-2.0.0.tgz");
            pkgs.insert("node_modules/JSONStream".into(), dep);
        });
        assert!(validate(&legacy, "up", "1.0.0", "cli").is_ok());
        for (name, tweak) in hostile {
            let err = validate(&lock(tweak), "up", "1.0.0", "cli");
            assert!(
                matches!(err, Err(AdapterLockError::Mismatch(_))),
                "{name} accepted"
            );
        }
    }
}
