use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RACY_WINDOW: Duration = Duration::from_secs(2);
/// Bounds the memo when callers name profiles that do not exist.
const MAX_ENTRIES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigStamp {
    /// No directory entry, which a reader resolves as no file at all.
    Absent,
    /// An entry whose target cannot be read: a dangling symlink or an
    /// unreadable path. The reader attempts it and fails, so it must not share
    /// `Absent`'s key with a deleted file.
    Unreadable,
    /// Target metadata of the file the reader opens.
    Readable {
        dev: u64,
        ino: u64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
        mode: u32,
    },
}

/// Whether every readable file is old enough that a same-length rewrite cannot
/// hide inside the filesystem's timestamp tick, so a stamp match proves the
/// content did not change.
fn settled(stamps: &[ConfigStamp], load_started: SystemTime) -> bool {
    stamps.iter().all(|stamp| match *stamp {
        ConfigStamp::Readable {
            mtime, mtime_nsec, ..
        } => {
            let mtime = UNIX_EPOCH
                + Duration::new(
                    u64::try_from(mtime).unwrap_or(0),
                    u32::try_from(mtime_nsec).unwrap_or(0),
                );
            load_started
                .duration_since(mtime)
                .is_ok_and(|age| age > RACY_WINDOW)
        }
        ConfigStamp::Absent | ConfigStamp::Unreadable => true,
    })
}

/// Values loaded from config files, reused while none of the files changed.
pub(crate) struct StampMemo<K, V, const N: usize>(Mutex<Vec<Entry<K, V, N>>>);

type Entry<K, V, const N: usize> = (K, [ConfigStamp; N], Arc<V>);

impl<K: PartialEq, V, const N: usize> StampMemo<K, V, N> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn entries(&self) -> MutexGuard<'_, Vec<Entry<K, V, N>>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// The value cached for `key` while `paths` keep their stamps, else `load`'s.
    /// Errors, and loads that raced a write or read a file too young to trust its
    /// stamp, are not kept.
    pub(crate) fn get_or_load<E>(
        &self,
        key: K,
        paths: [&Path; N],
        load: impl FnOnce() -> Result<V, E>,
    ) -> Result<Arc<V>, E> {
        let started = SystemTime::now();
        let stamps = paths.map(stamp);
        let hit = self
            .entries()
            .iter()
            .find(|(cached, at, _)| *cached == key && *at == stamps)
            .map(|(_, _, value)| Arc::clone(value));
        if let Some(value) = hit {
            return Ok(value);
        }
        let value = Arc::new(load()?);
        if paths.map(stamp) == stamps && settled(&stamps, started) {
            let mut entries = self.entries();
            entries.retain(|(cached, _, _)| *cached != key);
            if entries.len() >= MAX_ENTRIES {
                entries.clear();
            }
            entries.push((key, stamps, Arc::clone(&value)));
        }
        Ok(value)
    }
}

fn stamp(path: &Path) -> ConfigStamp {
    use std::os::unix::fs::MetadataExt;
    // Entry presence is stamped separately from target metadata: `chmod 000`
    // makes a fresh read fail while mtime can stay untouched, so mode and ctime
    // are part of it, and a dangling symlink has no target metadata to stamp.
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ConfigStamp::Absent;
        }
        // A denied directory hides whether the reader's file exists at all, so
        // it must not share `Absent`'s key with a deleted file.
        Err(_) => return ConfigStamp::Unreadable,
    }
    match std::fs::metadata(path) {
        Ok(meta) => ConfigStamp::Readable {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            mode: meta.mode(),
        },
        Err(_) => ConfigStamp::Unreadable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memo_drops_its_entries_at_the_cap() {
        let memo = StampMemo::<usize, usize, 1>::new();
        let missing = Path::new("/nonexistent/aoe-stamp-memo/config.toml");
        let loads = std::cell::Cell::new(0);
        let get = |key: usize| {
            memo.get_or_load(key, [missing], || {
                loads.set(loads.get() + 1);
                Ok::<_, ()>(key)
            })
            .unwrap()
        };
        for key in 0..=MAX_ENTRIES {
            get(key);
        }
        get(MAX_ENTRIES);
        assert_eq!(loads.get(), MAX_ENTRIES + 1, "the newest entry is kept");
        get(0);
        assert_eq!(loads.get(), MAX_ENTRIES + 2, "older entries were dropped");
    }
}
