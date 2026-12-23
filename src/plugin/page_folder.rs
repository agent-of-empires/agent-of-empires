//! The folder of files a plugin page loads beside its HTML. Its document has no cookie to sign in with, so a key
//! in the address stands in for that, and only what the folder held when it was listed is ever served.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

const MAX_FILES: usize = 2000;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Bounds the walk, which also visits folders and files it does not serve.
const MAX_ENTRIES: usize = 10_000;

/// Part of every key, so nobody can compute one from a public plugin. Each Daemon has its own.
static SECRET: LazyLock<[u8; 32]> = LazyLock::new(|| {
    use rand::RngExt;
    let mut bytes = [0; 32];
    rand::rng().fill(&mut bytes);
    bytes
});

pub struct PageFolder {
    root: PathBuf,
    key: String,
    files: BTreeMap<String, Listed>,
}

struct Listed {
    len: u64,
    hash: [u8; 32],
}

impl PageFolder {
    pub fn list(plugin_id: &str, dir: &Path, folder: &str) -> Result<Self> {
        ensure!(
            !folder
                .split('/')
                .any(|part| part.eq_ignore_ascii_case(".git")),
            "it is in a .git folder"
        );
        let root = dir.canonicalize()?.join(folder);
        ensure!(root.canonicalize()? == root, "it is a link");
        let mut files = BTreeMap::new();
        let mut bytes = 0;
        let mut entries = 0;
        let mut unread = vec![root.clone()];
        while let Some(dir) = unread.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                entries += 1;
                ensure!(
                    entries <= MAX_ENTRIES,
                    "it holds more than {MAX_ENTRIES} entries"
                );
                let path = entry.path();
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    // The pin does not cover `.git`, and nothing there is part of a page.
                    if !entry.file_name().eq_ignore_ascii_case(".git") {
                        unread.push(path);
                    }
                    continue;
                }
                let Some(name) = path.strip_prefix(&root)?.to_str() else {
                    continue;
                };
                if !kind.is_file() || content_type(name).is_none() {
                    continue;
                }
                let len = entry.metadata()?.len();
                bytes += len;
                ensure!(
                    files.len() < MAX_FILES && bytes <= MAX_BYTES,
                    "it holds more than {MAX_FILES} files or {MAX_BYTES} bytes"
                );
                let data = read_bounded(&path, len).with_context(|| format!("reading {name}"))?;
                let hash = Sha256::digest(&data).into();
                files.insert(name.to_string(), Listed { len, hash });
            }
        }
        let mut content = Sha256::new()
            .chain_update(*SECRET)
            .chain_update(Sha256::digest(plugin_id))
            .chain_update(Sha256::digest(folder));
        for (name, file) in &files {
            content.update(Sha256::digest(name));
            content.update(file.hash);
        }
        let key = content
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self { root, key, files })
    }

    /// Names this content of the folder; a changed file gives another one.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The content type and bytes of a listed file that is still the one listed.
    pub fn read(&self, name: &str) -> Option<(&'static str, Vec<u8>)> {
        let listed = self.files.get(name)?;
        let path = self.root.join(name);
        if path.canonicalize().ok()? != path {
            return None;
        }
        let data = read_bounded(&path, listed.len).ok()?;
        let hash: [u8; 32] = Sha256::digest(&data).into();
        (hash == listed.hash).then_some((content_type(name)?, data))
    }
}

fn read_bounded(path: &Path, len: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(len + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() as u64 == len, "it changed while it was read");
    Ok(data)
}

fn content_type(name: &str) -> Option<&'static str> {
    Some(match name.rsplit_once('.')?.1 {
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_listed_content_of_the_folder_is_served() {
        let plugin = tempfile::tempdir().unwrap();
        let dir = plugin.path().canonicalize().unwrap();
        std::fs::create_dir_all(dir.join("dist/parts")).unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        write("secret.js", "secret");
        write("dist/a.js", "a");
        write("dist/parts/b.css", "b");
        write("dist/page.html", "html");
        std::fs::create_dir_all(dir.join("dist/.git")).unwrap();
        write("dist/.git/hook.js", "hook");
        let link = |name: &str| {
            std::os::unix::fs::symlink(dir.join("secret.js"), dir.join(name)).unwrap();
        };
        link("dist/before.js");

        let list = || PageFolder::list("acme.board", &dir, "dist").unwrap();
        let folder = list();
        assert_eq!(
            folder.read("a.js"),
            Some(("text/javascript", b"a".to_vec()))
        );
        assert_eq!(folder.read("parts/b.css").unwrap().1, b"b");
        assert_eq!(list().key(), folder.key(), "the same content keeps its key");

        write("dist/late.js", "late");
        link("dist/late-link.js");
        for name in [
            "late.js",
            "late-link.js",
            "before.js",
            "page.html",
            ".git/hook.js",
            "../secret.js",
            "parts/../a.js",
            "/etc/passwd",
            "parts",
            "",
        ] {
            assert!(folder.read(name).is_none(), "{name:?}");
        }
        assert_ne!(list().key(), folder.key(), "an added file ends the key");

        write("dist/a.js", "A");
        assert!(folder.read("a.js").is_none(), "another content");
        std::fs::remove_file(dir.join("dist/parts/b.css")).unwrap();
        write("same.css", "b");
        std::os::unix::fs::symlink(dir.join("same.css"), dir.join("dist/parts/b.css")).unwrap();
        assert!(folder.read("parts/b.css").is_none(), "a link in its place");
        std::os::unix::fs::symlink(dir.join("dist"), dir.join("alias")).unwrap();
        assert!(PageFolder::list("acme.board", &dir, "alias").is_err());
        std::fs::create_dir_all(dir.join("dist/.GIT")).unwrap();
        write("dist/.GIT/a.js", "a");
        assert!(PageFolder::list("acme.board", &dir, "dist/.GIT").is_err());
    }

    #[test]
    fn a_folder_with_too_many_entries_is_refused_even_unserved() {
        let plugin = tempfile::tempdir().unwrap();
        let dir = plugin.path().canonicalize().unwrap();
        std::fs::create_dir_all(dir.join("dist/node_modules")).unwrap();
        std::fs::write(dir.join("dist/a.js"), "a").unwrap();
        assert!(PageFolder::list("acme.board", &dir, "dist").is_ok());
        for i in 0..MAX_ENTRIES {
            std::fs::write(dir.join(format!("dist/node_modules/{i}.txt")), "").unwrap();
        }
        let error = PageFolder::list("acme.board", &dir, "dist").err().unwrap();
        assert!(error.to_string().contains("entries"), "{error:#}");
    }
}
