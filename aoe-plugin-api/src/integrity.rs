//! Deterministic content hash over a plugin's source tree. Featured-index pins
//! and installs both verify against it.

use std::fs::File;
use std::io::{Error, ErrorKind, Read, Result};
use std::path::Path;

use sha2::{Digest, Sha256};

const HASH_PREFIX: &[u8] = b"aoe-plugin-tree-hash-v1\0";
const CHUNK_SIZE: usize = 64 * 1024;

pub const BUILD_OUTPUT_DIR: &str = ".aoe-build";

/// Hashes every file under `dir` except `.git` and the top-level build output.
/// Symlinks and other non-regular file entries are errors.
pub fn tree_hash(dir: &Path) -> Result<String> {
    tree_hash_interruptible(dir, || false)
}

/// Computes the same digest as [`tree_hash`], returning [`ErrorKind::Interrupted`]
/// if `cancelled` returns true at a checkpoint. Cancellation is cooperative;
/// it does not interrupt an in-progress filesystem operation.
pub fn tree_hash_interruptible(dir: &Path, cancelled: impl Fn() -> bool) -> Result<String> {
    let mut files = Vec::new();
    collect(dir, dir, &mut files, &cancelled)?;
    check_cancelled(&cancelled)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(HASH_PREFIX);
    for (rel, contents) in &files {
        check_cancelled(&cancelled)?;
        hasher.update(b"file\0");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update((contents.len() as u64).to_le_bytes());
        for chunk in contents.chunks(CHUNK_SIZE) {
            check_cancelled(&cancelled)?;
            hasher.update(chunk);
        }
    }
    check_cancelled(&cancelled)?;
    Ok(format_digest(&hasher.finalize()))
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(Error::new(
            ErrorKind::Interrupted,
            "plugin tree hash cancelled",
        ));
    }
    Ok(())
}

fn reading(error: Error, path: &Path) -> Error {
    Error::new(error.kind(), format!("reading {}: {error}", path.display()))
}

fn non_regular_file(path: &Path) -> Error {
    Error::new(
        ErrorKind::InvalidData,
        format!(
            "plugin tree contains a non-regular file ({})",
            path.display()
        ),
    )
}

fn collect(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, Vec<u8>)>,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    for entry in std::fs::read_dir(dir).map_err(|e| reading(e, dir))? {
        check_cancelled(cancelled)?;
        let entry = entry.map_err(|e| reading(e, dir))?;
        if entry.file_name() == ".git" {
            continue;
        }
        if dir == root && entry.file_name() == BUILD_OUTPUT_DIR {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| reading(e, &path))?;
        if file_type.is_symlink() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!(
                    "plugin tree contains a symlink ({}); symlinks are not allowed in a hashed tree",
                    path.display()
                ),
            ));
        }
        if file_type.is_dir() {
            collect(root, &path, out, cancelled)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .expect("entry path is under root")
                .to_str()
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidData,
                        format!("non-UTF-8 path in plugin tree: {}", path.display()),
                    )
                })?
                .replace('\\', "/");
            let contents = read_file(&path, cancelled)?;
            out.push((rel, contents));
        } else {
            return Err(non_regular_file(&path));
        }
    }
    Ok(())
}

fn read_file(path: &Path, cancelled: &impl Fn() -> bool) -> Result<Vec<u8>> {
    check_cancelled(cancelled)?;
    // The entry type check rejects stable FIFOs before this open. The tree
    // must not be concurrently modified: a replacement can race the check.
    let mut file = File::open(path).map_err(|e| reading(e, path))?;
    if !file.metadata().map_err(|e| reading(e, path))?.is_file() {
        return Err(non_regular_file(path));
    }

    let mut contents = Vec::new();
    let mut chunk = [0; CHUNK_SIZE];
    loop {
        check_cancelled(cancelled)?;
        match file.read(&mut chunk) {
            Ok(0) => return Ok(contents),
            Ok(n) => contents.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(reading(e, path)),
        }
    }
}

fn format_digest(digest: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(7 + digest.len() * 2);
    out.push_str("sha256:");
    for byte in digest {
        write!(out, "{byte:02x}").expect("writing hex to a String cannot fail");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, contents: &[u8]) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn hash_is_stable_prefixed_and_sensitive_to_content_and_path() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "aoe-plugin.toml", b"id = \"a.b\"\n");
        write(dir.path(), "src/main.rs", b"fn main() {}\n");
        let first = tree_hash(dir.path()).unwrap();
        assert_eq!(first, tree_hash(dir.path()).unwrap(), "stable across runs");
        assert!(first.starts_with("sha256:"));

        write(dir.path(), "src/main.rs", b"fn main() { 1; }\n");
        assert_ne!(first, tree_hash(dir.path()).unwrap(), "content is hashed");

        let a = tempfile::tempdir().unwrap();
        write(a.path(), "x", b"1");
        write(a.path(), "y", b"2");
        let b = tempfile::tempdir().unwrap();
        write(b.path(), "x", b"2");
        write(b.path(), "y", b"1");
        assert_ne!(
            tree_hash(a.path()).unwrap(),
            tree_hash(b.path()).unwrap(),
            "which path holds which bytes matters"
        );
    }

    #[test]
    fn top_level_git_and_build_output_dirs_are_skipped() {
        let bare = tempfile::tempdir().unwrap();
        write(bare.path(), "aoe-plugin.toml", b"x");
        let expected = tree_hash(bare.path()).unwrap();

        for junk in [
            ".git/config".to_string(),
            format!("{BUILD_OUTPUT_DIR}/venv/pyvenv.cfg"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), "aoe-plugin.toml", b"x");
            write(dir.path(), &junk, b"junk");
            assert_eq!(tree_hash(dir.path()).unwrap(), expected, "{junk}");
        }

        let nested = tempfile::tempdir().unwrap();
        write(nested.path(), "aoe-plugin.toml", b"x");
        write(nested.path(), "sub/.aoe-build/hidden", b"payload");
        assert_ne!(
            tree_hash(nested.path()).unwrap(),
            expected,
            "only the top-level build output dir is skipped"
        );
    }

    #[test]
    fn cancellation_is_observed_during_hashing() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "large", &vec![b'x'; 8 * CHUNK_SIZE]);
        let checkpoints = std::cell::Cell::new(0);
        let err = tree_hash_interruptible(dir.path(), || {
            let count = checkpoints.get() + 1;
            checkpoints.set(count);
            count == 5
        })
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Interrupted);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_is_rejected_without_waiting_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(dir.path().join("pipe"))
            .status()
            .unwrap()
            .success());

        let path = dir.path().to_path_buf();
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            _ = send.send(tree_hash(&path));
        });
        let err = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("tree_hash blocked on a FIFO with no writer")
            .unwrap_err();
        worker.join().unwrap();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("non-regular file"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_rejected_outside_the_build_output_dir() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "real", b"x");
        std::os::unix::fs::symlink("real", dir.path().join("link")).unwrap();
        let err = tree_hash(dir.path()).unwrap_err().to_string();
        assert!(err.contains("symlink"), "got: {err}");

        let nested = tempfile::tempdir().unwrap();
        write(nested.path(), "aoe-plugin.toml", b"x");
        let sub = nested.path().join("sub").join(".aoe-build");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("real"), b"x").unwrap();
        std::os::unix::fs::symlink("real", sub.join("link")).unwrap();
        let err = tree_hash(nested.path()).unwrap_err().to_string();
        assert!(
            err.contains("symlink"),
            "a nested build dir is still hashed"
        );

        let skipped = tempfile::tempdir().unwrap();
        write(skipped.path(), "aoe-plugin.toml", b"x");
        let build = skipped.path().join(BUILD_OUTPUT_DIR).join("bin");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(build.join("real"), b"x").unwrap();
        std::os::unix::fs::symlink("real", build.join("python3")).unwrap();
        assert!(tree_hash(skipped.path()).is_ok());
    }
}
