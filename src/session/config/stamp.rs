use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RACY_WINDOW: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ConfigStamp {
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

impl ConfigStamp {
    pub(crate) fn mtime(&self) -> Option<SystemTime> {
        match *self {
            Self::Readable {
                mtime, mtime_nsec, ..
            } => Some(
                UNIX_EPOCH
                    + Duration::new(
                        u64::try_from(mtime).unwrap_or(0),
                        u32::try_from(mtime_nsec).unwrap_or(0),
                    ),
            ),
            Self::Absent | Self::Unreadable => None,
        }
    }
}

/// Whether every readable file is old enough that a same-length rewrite cannot
/// hide inside the filesystem's timestamp tick, so a stamp match proves the
/// content did not change.
pub(crate) fn settled(stamps: &[ConfigStamp], load_started: SystemTime) -> bool {
    stamps.iter().filter_map(ConfigStamp::mtime).all(|mtime| {
        load_started
            .duration_since(mtime)
            .is_ok_and(|age| age > RACY_WINDOW)
    })
}

pub(crate) fn stamp(path: &Path) -> ConfigStamp {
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
