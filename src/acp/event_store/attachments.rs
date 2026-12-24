//! Prompt attachment blobs, stored beside the event that references them.

use super::EventStore;
use crate::daemon::{PromptAttachmentKind, PromptAttachmentRef};
use crate::events;
use rusqlite::{params, params_from_iter};

/// A decoded attachment ready to persist; the storage side of `PromptAttachmentUpload`.
#[derive(Clone)]
pub struct AttachmentBlob {
    pub id: String,
    pub kind: PromptAttachmentKind,
    pub mime_type: String,
    pub name: Option<String>,
    pub data: Vec<u8>,
}

impl AttachmentBlob {
    /// The metadata-only ref events carry in place of the bytes.
    pub fn to_ref(&self) -> crate::daemon::PromptAttachmentRef {
        crate::daemon::PromptAttachmentRef {
            id: self.id.clone(),
            kind: self.kind,
            mime_type: self.mime_type.clone(),
            name: self.name.clone(),
            size: self.data.len() as u64,
        }
    }
}

impl EventStore {
    /// Persist a blob keyed to its `UserPromptSent` seq, so retention and
    /// session delete drop it with that event.
    pub fn record_attachment(&self, session_id: &str, seq: u64, blob: &AttachmentBlob) -> bool {
        let now_ms = crate::time::Timestamp::now().as_millis();
        events::insert_attachment(
            &self.conn(),
            &self.schema,
            session_id,
            seq,
            &blob.id,
            blob.kind.as_str(),
            &blob.mime_type,
            blob.name.as_deref(),
            &blob.data,
            now_ms,
        )
    }

    pub fn delete_attachments_for_seq(&self, session_id: &str, seq: u64) {
        events::delete_attachments_for_seq(&self.conn(), &self.schema, session_id, seq);
    }

    /// One attachment's MIME type and bytes.
    pub fn load_attachment(
        &self,
        session_id: &str,
        attachment_id: &str,
    ) -> Option<(String, Vec<u8>)> {
        events::load_attachment(&self.conn(), &self.schema, session_id, attachment_id)
    }

    /// Buffer a blob for a queued prompt, keyed by the prompt's `ref_id`
    /// until it has a `UserPromptSent` seq.
    pub fn record_pending_attachment(
        &self,
        session_id: &str,
        ref_id: &str,
        blob: &AttachmentBlob,
    ) -> bool {
        let now_ms = crate::time::Timestamp::now().as_millis();
        events::insert_pending_attachment(
            &self.conn(),
            &self.schema,
            session_id,
            ref_id,
            &blob.id,
            blob.kind.as_str(),
            &blob.mime_type,
            blob.name.as_deref(),
            &blob.data,
            now_ms,
        )
    }

    pub fn load_pending_attachments_for_ref(
        &self,
        session_id: &str,
        ref_id: &str,
    ) -> Vec<AttachmentBlob> {
        events::load_pending_attachments_for_ref(&self.conn(), &self.schema, session_id, ref_id)
            .into_iter()
            .filter_map(|(id, kind, mime_type, name, data)| {
                Some(AttachmentBlob {
                    id,
                    kind: PromptAttachmentKind::from_tag(&kind)?,
                    mime_type,
                    name,
                    data,
                })
            })
            .collect()
    }

    pub fn delete_pending_attachments_for_ref(&self, session_id: &str, ref_id: &str) {
        events::delete_pending_attachments_for_ref(&self.conn(), &self.schema, session_id, ref_id);
    }

    /// Stage immutable blobs before the queue file can point at them. `Ok(false)` means over cap.
    pub fn stage_pending_attachments(
        &self,
        session_id: &str,
        ref_id: &str,
        blobs: &[AttachmentBlob],
        limit: u64,
    ) -> rusqlite::Result<bool> {
        if blobs.is_empty() {
            return Ok(true);
        }
        let conn = self.conn();
        let table = self.schema.pending_attachments_table();
        let synchronous: i64 = conn.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
        // The queue file can survive a power loss after this transaction.
        conn.pragma_update(None, "synchronous", "FULL")?;
        let result = (|| {
            let tx = conn.unchecked_transaction()?;
            let stored: i64 = tx.query_row(
                &format!(
                    "SELECT COALESCE(SUM(LENGTH(data)), 0) FROM {table} WHERE session_id = ?1"
                ),
                [session_id],
                |row| row.get(0),
            )?;
            let incoming: u64 = blobs.iter().map(|blob| blob.data.len() as u64).sum();
            if (stored as u64).saturating_add(incoming) > limit {
                return Ok(false);
            }
            {
                let mut insert = tx.prepare(&format!(
                    "INSERT INTO {table}
                     (session_id, ref_id, attachment_id, kind, mime_type, name, data, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
                ))?;
                let now = crate::time::Timestamp::now().as_millis();
                for blob in blobs {
                    insert.execute(params![
                        session_id,
                        ref_id,
                        blob.id,
                        blob.kind.as_str(),
                        blob.mime_type,
                        blob.name,
                        blob.data,
                        now,
                    ])?;
                }
            }
            tx.commit()?;
            Ok(true)
        })();
        if let Err(error) = conn.pragma_update(None, "synchronous", synchronous) {
            tracing::warn!(%error, "could not restore event-store synchronous mode");
        }
        result
    }

    /// Resolve only the durable row's attachment IDs, in manifest order.
    /// An incomplete manifest yields no blobs.
    pub fn load_pending_attachments_for_refs(
        &self,
        session_id: &str,
        ref_id: &str,
        refs: &[PromptAttachmentRef],
    ) -> Vec<AttachmentBlob> {
        if refs.is_empty() {
            return Vec::new();
        }
        let load = || {
            let conn = self.conn();
            let mut select = conn.prepare(&format!(
                "SELECT kind, mime_type, name, data FROM {}
                 WHERE session_id = ?1 AND ref_id = ?2 AND attachment_id = ?3",
                self.schema.pending_attachments_table()
            ))?;
            refs.iter()
                .map(|r| {
                    select.query_row(params![session_id, ref_id, r.id], |row| {
                        let kind: String = row.get(0)?;
                        Ok(AttachmentBlob {
                            id: r.id.clone(),
                            kind: PromptAttachmentKind::from_tag(&kind)
                                .ok_or(rusqlite::Error::InvalidQuery)?,
                            mime_type: row.get(1)?,
                            name: row.get(2)?,
                            data: row.get(3)?,
                        })
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        };
        load().unwrap_or_else(|error| {
            tracing::warn!(%session_id, %ref_id, %error, "could not load queued attachments");
            Vec::new()
        })
    }

    /// After a confirmed write retain its manifest; after a rollback delete only its staged IDs.
    pub fn clean_pending_attachments<'a>(
        &self,
        session_id: &'a str,
        ref_id: &'a str,
        ids: impl ExactSizeIterator<Item = &'a str>,
        keep_ids: bool,
    ) {
        if ids.len() == 0 {
            if keep_ids {
                self.delete_pending_attachments_for_ref(session_id, ref_id);
            }
            return;
        }
        let op = if keep_ids { "NOT IN" } else { "IN" };
        let placeholders = vec!["?"; ids.len()].join(", ");
        let sql = format!(
            "DELETE FROM {} WHERE session_id = ? AND ref_id = ?
             AND attachment_id {op} ({placeholders})",
            self.schema.pending_attachments_table()
        );
        if let Err(error) = self.conn().execute(
            &sql,
            params_from_iter([session_id, ref_id].into_iter().chain(ids)),
        ) {
            tracing::warn!(%session_id, %ref_id, %error, "could not clean queued attachments");
        }
    }

    /// Prune queued blobs older than `max_age`, so a prompt queued against a
    /// session that never idles again cannot buffer bytes forever.
    pub fn prune_pending_attachments_older_than(&self, max_age: std::time::Duration) -> usize {
        let cutoff_ms =
            crate::time::Timestamp::now().as_millis() - (max_age.as_millis() as i64).max(0);
        events::prune_pending_attachments_older_than(&self.conn(), &self.schema, cutoff_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::acp::state::Event;

    fn img_blob(id: &str) -> AttachmentBlob {
        AttachmentBlob {
            id: id.to_string(),
            kind: PromptAttachmentKind::Image,
            mime_type: "image/png".into(),
            name: Some("shot.png".into()),
            data: vec![0x89, 0x50, 0x4E, 0x47, 1, 2, 3],
        }
    }

    #[test]
    fn staged_replacement_cannot_shadow_the_committed_attachment_manifest() {
        let (_tmp, store) = open_store(1000);
        let old = img_blob("old");
        let mut new = img_blob("new");
        new.data[6] = 4;
        let mut collision = old.clone();
        collision.data[0] = 0;
        assert!(store.record_pending_attachment("s", "p", &old));
        let old_refs = [old.to_ref()];
        let new_refs = [new.to_ref()];
        let batch = [new, collision];

        assert!(store
            .stage_pending_attachments("s", "p", &batch, 100)
            .is_err());
        assert!(store
            .load_pending_attachments_for_refs("s", "p", &new_refs)
            .is_empty());
        assert_eq!(
            store.load_pending_attachments_for_refs("s", "p", &old_refs)[0].data,
            old.data
        );

        assert!(!store
            .stage_pending_attachments("s", "p", &batch[..1], 13)
            .unwrap());
        assert!(store
            .stage_pending_attachments("s", "p", &batch[..1], 100)
            .unwrap());
        assert_eq!(
            store.load_pending_attachments_for_refs("s", "p", &old_refs)[0].data,
            old.data
        );

        store.clean_pending_attachments("s", "p", new_refs.iter().map(|r| r.id.as_str()), true);
        assert!(store
            .load_pending_attachments_for_refs("s", "p", &old_refs)
            .is_empty());
        assert_eq!(
            store.load_pending_attachments_for_refs("s", "p", &new_refs)[0].data,
            batch[0].data
        );
    }

    fn record_prompt_with_attachment(store: &EventStore, session_id: &str, id: &str) {
        let prompt = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: "look at this".into(),
            attachments: vec![crate::daemon::PromptAttachmentRef {
                id: id.to_string(),
                kind: PromptAttachmentKind::Image,
                mime_type: "image/png".into(),
                name: Some("shot.png".into()),
                size: 7,
            }],
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        store
            .record(
                session_id,
                1,
                &prompt,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        assert!(store.record_attachment(session_id, 1, &img_blob(id)));
    }

    #[test]
    fn attachments_load_per_session_and_leave_with_their_prompt() {
        let (_tmp, store) = open_store(1000);
        record_prompt_with_attachment(&store, "s-1", "a1");
        record_prompt_with_attachment(&store, "s-2", "b1");
        let (mime, bytes) = store.load_attachment("s-1", "a1").expect("blob present");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, vec![0x89, 0x50, 0x4E, 0x47, 1, 2, 3]);
        assert!(
            store.load_attachment("s-2", "a1").is_none(),
            "scoped per session"
        );
        assert!(store.load_attachment("s-1", "nope").is_none());

        store.delete_session("s-1");
        assert!(store.load_attachment("s-1", "a1").is_none());
        assert!(
            store.load_attachment("s-2", "b1").is_some(),
            "sibling untouched"
        );

        let (_tmp, store) = open_store(3);
        record_prompt_with_attachment(&store, "s-1", "a1");
        record_from(&store, "s-1", 2, (2..=20).map(|_| Event::ThinkingStarted));
        assert!(
            store.load_attachment("s-1", "a1").is_none(),
            "attachment blob outlived its pruned prompt event"
        );
    }
}
