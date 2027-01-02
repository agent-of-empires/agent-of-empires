use std::{cell::RefCell, io};

use pulldown_cmark::disk::ByteSource;
use rusqlite::{blob::Blob, OptionalExtension};

use super::EventStore;
use crate::acp::{
    protocol::{RetainedSourceMeta, RetainedSourceQuery, RETAINED_SOURCE_BLOCK_BYTES},
    transcript::event::{has_retained_payload, matches_header},
};

#[allow(
    clippy::large_enum_variant,
    reason = "the read result carries one metadata struct per block"
)]
pub enum RetainedSourceRead {
    Changed,
    InvalidCursor,
    Block {
        meta: RetainedSourceMeta,
        bytes: Vec<u8>,
    },
}

impl EventStore {
    pub fn retained_source(
        &self,
        session: &str,
        query: &RetainedSourceQuery,
    ) -> anyhow::Result<RetainedSourceRead> {
        if (query.seq.is_some() && query.history_identity.is_none())
            || (query.offset != 0 && query.seq.is_none())
        {
            return Ok(RetainedSourceRead::InvalidCursor);
        }
        let mut connection = self.read_conn();
        let transaction = connection.transaction()?;
        let identity = super::identity::read(&transaction, session)?;
        if query
            .history_identity
            .as_ref()
            .is_some_and(|expected| *expected != identity)
        {
            return Ok(RetainedSourceRead::Changed);
        }
        #[cfg(any(test, debug_assertions))]
        self.pause_retained_read(
            session,
            super::retained_test_support::RetainedReadStage::Snapshot,
        );
        let table = self.schema.events_table();
        let (highest, lowest): (Option<i64>, Option<i64>) = transaction.query_row(
            &format!(
                "SELECT
                   (SELECT seq FROM {table} WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1),
                   (SELECT seq FROM {table} WHERE session_id = ?1 ORDER BY seq ASC LIMIT 1)"
            ),
            [session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let highest_seq = highest.map(u64::try_from).transpose()?.unwrap_or(0);
        let lowest_seq = lowest.map(u64::try_from).transpose()?;
        let (comparison, sequence) = match query.seq {
            Some(seq) => ("=", seq),
            None => (">", query.after),
        };
        let found: Option<(i64, i64, i64, i64, Option<String>)> = transaction.query_row(
            &format!(
                "SELECT rowid, seq, created_at, scope, CASE WHEN qualification_json IS NULL THEN NULL ELSE json_remove(qualification_json, '$.native_autonomous.stop_reason') END FROM {table} WHERE session_id = ?1 AND seq {comparison} ?2 ORDER BY seq LIMIT 1"
            ),
            rusqlite::params![session, i64::try_from(sequence).unwrap_or(i64::MAX)], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
            },
        ).optional()?;
        let mut meta = RetainedSourceMeta {
            history_identity: identity,
            highest_seq,
            lowest_seq,
            seq: None,
            total_bytes: 0,
            offset: query.offset,
            omitted: false,
            invalid: false,
            recorded_at: None,
            ends_import: false,
            scope: None,
            operation: None,
            prompt_observation: None,
            output_uncertainty: None,
            clear_after_seq: None,
            native_autonomous: false,
            connection_unavailable: false,
        };
        let bytes = match found {
            Some((rowid, seq, created_at, scope, qualification)) => {
                let metadata = crate::acp::event_sender::EventMetadata::decode_private(
                    scope,
                    qualification.as_deref(),
                )?;
                meta.scope = Some(metadata.scope.public());
                meta.operation = metadata.operation;
                meta.prompt_observation = metadata.prompt_observation;
                meta.output_uncertainty = metadata.output_uncertainty;
                meta.clear_after_seq = metadata.clear_after_seq;
                meta.native_autonomous = metadata.native_autonomous.is_some();
                meta.seq = Some(u64::try_from(seq)?);
                meta.recorded_at = crate::time::Timestamp::from_millis(created_at);
                let blob =
                    transaction.blob_open(rusqlite::MAIN_DB, table, "event_json", rowid, true)?;
                let source = BlobSource {
                    blob: &blob,
                    page: RefCell::new(Page {
                        start: 0,
                        length: 0,
                        bytes: [0; 256],
                    }),
                };
                let visible = match has_retained_payload(&source) {
                    Ok(visible) => visible,
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        meta.invalid = true;
                        false
                    }
                    Err(error) => return Err(error.into()),
                };
                if visible {
                    meta.total_bytes = blob.len() as u64;
                    if query.offset > meta.total_bytes {
                        return Ok(RetainedSourceRead::InvalidCursor);
                    }
                    let length = usize::try_from(
                        (meta.total_bytes - query.offset).min(RETAINED_SOURCE_BLOCK_BYTES as u64),
                    )?;
                    let mut bytes = vec![0; length];
                    blob.read_at_exact(&mut bytes, usize::try_from(query.offset)?)?;
                    bytes
                } else {
                    if !meta.invalid && matches_header(&source, &["AcpSessionAssigned"])? {
                        if valid_session_assigned(&source)? {
                            meta.ends_import = true;
                        } else {
                            meta.invalid = true;
                        }
                    }
                    if !meta.invalid && matches_header(&source, &["AcpConnectionUnavailable"])? {
                        if valid_connection_unavailable(&source)? {
                            meta.connection_unavailable = true;
                        } else {
                            meta.invalid = true;
                        }
                    }
                    if query.offset != 0 {
                        return Ok(RetainedSourceRead::InvalidCursor);
                    }
                    meta.omitted = true;
                    Vec::new()
                }
            }
            None => {
                if query.seq.is_some() {
                    return Ok(RetainedSourceRead::InvalidCursor);
                }
                Vec::new()
            }
        };
        transaction.commit()?;
        Ok(RetainedSourceRead::Block { meta, bytes })
    }
}

struct Page {
    start: u64,
    length: usize,
    bytes: [u8; 256],
}

#[derive(serde::Deserialize)]
enum SessionAssignedRecord {
    AcpSessionAssigned {
        acp_session_id: String,
        #[serde(default)]
        connection_ready: Option<bool>,
    },
}

#[derive(serde::Deserialize)]
enum ConnectionUnavailableRecord {
    AcpConnectionUnavailable {
        source: crate::acp::state::AcpConnectionSource,
        cause: crate::acp::state::AcpConnectionCause,
        phase: crate::acp::state::AcpConnectionPhase,
    },
}

struct BlobReader<'a, 'connection> {
    source: &'a BlobSource<'a, 'connection>,
    offset: u64,
}

impl io::Read for BlobReader<'_, '_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.source.read_at(self.offset, buffer)?;
        self.offset += count as u64;
        Ok(count)
    }
}

fn valid_session_assigned(source: &BlobSource<'_, '_>) -> io::Result<bool> {
    let reader = BlobReader { source, offset: 0 };
    Ok(
        serde_json::from_reader::<_, SessionAssignedRecord>(reader).is_ok_and(
            |SessionAssignedRecord::AcpSessionAssigned {
                 acp_session_id,
                 connection_ready,
             }| {
                let _ready = connection_ready;
                !acp_session_id.is_empty()
            },
        ),
    )
}

fn valid_connection_unavailable(source: &BlobSource<'_, '_>) -> io::Result<bool> {
    let reader = BlobReader { source, offset: 0 };
    let Ok(ConnectionUnavailableRecord::AcpConnectionUnavailable {
        source,
        cause,
        phase,
    }) = serde_json::from_reader(reader)
    else {
        return Ok(false);
    };
    let _fields = (source, cause, phase);
    Ok(true)
}
struct BlobSource<'a, 'connection> {
    blob: &'a Blob<'connection>,
    page: RefCell<Page>,
}
impl ByteSource for BlobSource<'_, '_> {
    fn len(&self) -> u64 {
        self.blob.len() as u64
    }
    fn read_at(&self, offset: u64, destination: &mut [u8]) -> io::Result<usize> {
        if offset > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid retained source offset",
            ));
        }
        let count = usize::try_from((self.len() - offset).min(destination.len() as u64))
            .map_err(io::Error::other)?;
        let mut copied = 0;
        let mut page = self.page.borrow_mut();
        while copied < count {
            let position = offset + copied as u64;
            let start = position / page.bytes.len() as u64 * page.bytes.len() as u64;
            if page.length == 0 || page.start != start {
                page.start = start;
                page.length = usize::try_from((self.len() - start).min(page.bytes.len() as u64))
                    .map_err(io::Error::other)?;
                let length = page.length;
                self.blob
                    .read_at_exact(&mut page.bytes[..length], start as usize)
                    .map_err(io::Error::other)?;
            }
            let index = (position - start) as usize;
            let length = (count - copied).min(page.length - index);
            destination[copied..copied + length]
                .copy_from_slice(&page.bytes[index..index + length]);
            copied += length;
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests;
