use std::{
    io::{self, Write},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use anyhow::{Context as _, Result};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::{
    invalid,
    invocation::{Invocations, Replay},
    Context, Disk,
};
use crate::acp::{
    client::HttpClient,
    protocol::{RetainedSourceMeta, RetainedSourceQuery, RETAINED_SOURCE_BLOCK_BYTES},
    transcript::{event::View, reducer::Projection},
};

#[derive(Clone, Default)]
pub struct Cancellation {
    flag: Arc<AtomicBool>,
    network: CancellationToken,
}
impl Cancellation {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
        self.network.cancel();
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
    pub async fn cancelled(&self) {
        self.network.cancelled().await;
    }
}

pub struct Loaded {
    pub context: Rc<Context>,
    pub projection: Projection<Disk>,
    pub invocations: Invocations,
    pub identity: String,
    pub highest_seq: u64,
    pub incomplete: bool,
}

pub fn read(
    http: &HttpClient,
    session: &str,
    runtime: &Handle,
    cancellation: &Cancellation,
) -> Result<Loaded> {
    let context = Context::new(Arc::clone(&cancellation.flag))?;
    let mut model = Replay::new(Rc::clone(&context))?;
    let mut query = RetainedSourceQuery::default();
    let mut cap = None;
    let mut incomplete = false;
    loop {
        let (meta, response) = request(http, session, &query, runtime, cancellation)?;
        verify(&meta, &query, cap)?;
        cap.get_or_insert((meta.highest_seq, meta.lowest_seq));
        query
            .history_identity
            .get_or_insert_with(|| meta.history_identity.clone());
        let Some(sequence) = meta.seq else {
            body(response, &mut io::sink(), 0, runtime, cancellation)?;
            if query.after < meta.highest_seq {
                return Err(invalid("retained snapshot ended before its high sequence").into());
            }
            break;
        };
        incomplete |= meta.invalid || sequence != query.after.saturating_add(1);
        let metadata = retained_metadata(&meta);
        if meta.omitted {
            body(response, &mut io::sink(), 0, runtime, cancellation)?;
            let event = if meta.ends_import {
                View::AcpSessionAssigned
            } else {
                View::Other
            };
            apply_with_metadata(
                &context,
                &mut model,
                sequence,
                event,
                meta.recorded_at,
                &metadata,
            )?;
        } else {
            let total = meta.total_bytes;
            let recorded_at = meta.recorded_at;
            let mut writer = context.spool.writer();
            let mut offset = (total - meta.offset).min(RETAINED_SOURCE_BLOCK_BYTES as u64);
            body(response, &mut writer, offset, runtime, cancellation)?;
            while offset < total {
                query.seq = Some(sequence);
                query.offset = offset;
                let (meta, response) = request(http, session, &query, runtime, cancellation)?;
                verify(&meta, &query, cap)?;
                if meta.omitted
                    || meta.invalid
                    || meta.total_bytes != total
                    || meta.recorded_at != recorded_at
                    || retained_metadata(&meta) != metadata
                {
                    return Err(invalid("retained event changed during read").into());
                }
                let count = (total - offset).min(RETAINED_SOURCE_BLOCK_BYTES as u64);
                body(response, &mut writer, count, runtime, cancellation)?;
                offset += count;
            }
            let input = writer.finish()?;
            let event = context
                .store
                .with_transaction(|_| context.parse(input).and_then(|value| context.event(value)));
            match event {
                Ok(event) => apply_with_metadata(
                    &context,
                    &mut model,
                    sequence,
                    event,
                    recorded_at,
                    &metadata,
                )?,
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    incomplete = true;
                    apply_with_metadata(
                        &context,
                        &mut model,
                        sequence,
                        View::Other,
                        recorded_at,
                        &metadata,
                    )?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        query.after = sequence;
        query.seq = None;
        query.offset = 0;
        if sequence == meta.highest_seq {
            break;
        }
    }
    let (highest_seq, _) = cap.ok_or_else(|| invalid("retained snapshot metadata missing"))?;
    let identity = query
        .history_identity
        .ok_or_else(|| invalid("retained snapshot identity missing"))?;
    let (projection, invocations) = model.into_projection()?;
    Ok(Loaded {
        context,
        projection,
        invocations,
        identity,
        highest_seq,
        incomplete,
    })
}

pub fn probe(
    http: &HttpClient,
    session: &str,
    runtime: &Handle,
    cancellation: &Cancellation,
) -> Result<RetainedSourceMeta> {
    let query = RetainedSourceQuery {
        after: u64::MAX,
        ..Default::default()
    };
    let (meta, response) = request(http, session, &query, runtime, cancellation)?;
    verify(&meta, &query, None)?;
    if meta.seq.is_some() || meta.total_bytes != 0 {
        return Err(invalid("retained identity probe returned an event").into());
    }
    body(response, &mut io::sink(), 0, runtime, cancellation)?;
    Ok(meta)
}

fn retained_metadata(meta: &RetainedSourceMeta) -> crate::acp::event_sender::EventMetadata {
    use crate::acp::event_sender::{EventMetadata, EventScope};
    use crate::acp::protocol::AcpEventScope;
    EventMetadata {
        scope: match meta.scope {
            Some(AcpEventScope::SessionCurrent) => EventScope::SessionCurrent,
            Some(AcpEventScope::OperationCurrent) => EventScope::OperationCurrent,
            _ => EventScope::HistoryOnly,
        },
        operation: meta.operation,
        prompt_observation: meta.prompt_observation,
        output_uncertainty: meta.output_uncertainty,
        clear_after_seq: meta.clear_after_seq,
        native_autonomous: meta.native_autonomous.clone(),
        ..EventMetadata::history()
    }
}

fn apply_with_metadata(
    context: &Context,
    model: &mut Replay,
    sequence: u64,
    event: View<'_, Disk>,
    recorded_at: Option<crate::time::Timestamp>,
    metadata: &crate::acp::event_sender::EventMetadata,
) -> io::Result<()> {
    context.store.with_transaction(|_| {
        model.apply_recorded(sequence, event, recorded_at, metadata)?;
        Ok(())
    })
}

fn request(
    http: &HttpClient,
    session: &str,
    query: &RetainedSourceQuery,
    runtime: &Handle,
    cancellation: &Cancellation,
) -> Result<(RetainedSourceMeta, reqwest::Response)> {
    runtime.block_on(async {
        tokio::select! {
            _ = cancellation.network.cancelled() => Err(cancelled().into()),
            response = http.retained_source(session, query) => response.map_err(anyhow::Error::from),
        }
    })
}

fn body(
    mut response: reqwest::Response,
    destination: &mut impl Write,
    expected: u64,
    runtime: &Handle,
    cancellation: &Cancellation,
) -> Result<()> {
    runtime.block_on(async {
        tokio::select! {
            _ = cancellation.network.cancelled() => Err(cancelled().into()),
            result = async {
                let mut received = 0u64;
                while let Some(chunk) = response.chunk().await.context("read retained source response")? {
                    let next = received.checked_add(chunk.len() as u64).ok_or_else(|| invalid("retained block length overflow"))?;
                    if next > expected { return Err(invalid("retained source block exceeds requested range").into()) }
                    destination.write_all(&chunk).context("store retained source bytes")?;
                    received = next;
                }
                if received != expected { return Err(invalid("incomplete retained source block").into()) }
                Ok(())
            } => result,
        }
    })
}

fn verify(
    meta: &RetainedSourceMeta,
    query: &RetainedSourceQuery,
    cap: Option<(u64, Option<u64>)>,
) -> io::Result<()> {
    if meta.offset != query.offset
        || query
            .history_identity
            .as_ref()
            .is_some_and(|identity| *identity != meta.history_identity)
        || cap.is_some_and(|cap| cap != (meta.highest_seq, meta.lowest_seq))
        || query.seq.is_some_and(|sequence| meta.seq != Some(sequence))
        || meta
            .seq
            .is_some_and(|sequence| sequence <= query.after || sequence > meta.highest_seq)
        || (meta.omitted && meta.total_bytes != 0)
        || (meta.invalid && !meta.omitted)
        || meta.offset > meta.total_bytes
    {
        return Err(invalid("inconsistent retained source metadata"));
    }
    Ok(())
}
fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "retained read cancelled")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::control_protocol::{NativeAutonomousPhase, NativeAutonomousSource};
    use crate::acp::event_sender::{NativeAutonomousIdentity, NativeAutonomousMetadata};
    use crate::acp::state::NativeEventOrigin;
    use std::sync::Arc;

    #[test]
    fn retained_metadata_carries_native_autonomous() {
        let origin = NativeEventOrigin {
            context: serde_json::from_value(serde_json::json!(vec![0u8; 32])).unwrap(),
            generation: 1,
            attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::nil())).unwrap(),
            producer: uuid::Uuid::nil(),
            owner: None,
        };
        let autonomous = Arc::new(NativeAutonomousMetadata {
            identity: Arc::new(NativeAutonomousIdentity {
                origin,
                root_session_id: "root".into(),
                run_id: uuid::Uuid::nil(),
                ordinal: 1,
                source: NativeAutonomousSource::QueuedMessage,
            }),
            phase: NativeAutonomousPhase::Started,
            stop_reason: None,
            qualified: true,
        });
        let meta = RetainedSourceMeta {
            history_identity: "identity".into(),
            highest_seq: 1,
            lowest_seq: Some(1),
            seq: Some(1),
            total_bytes: 0,
            offset: 0,
            omitted: true,
            invalid: false,
            recorded_at: None,
            ends_import: false,
            scope: Some(crate::acp::protocol::AcpEventScope::HistoryOnly),
            operation: None,
            prompt_observation: None,
            output_uncertainty: None,
            clear_after_seq: None,
            native_autonomous: Some(Arc::clone(&autonomous)),
        };
        let metadata = retained_metadata(&meta);
        assert_eq!(metadata.native_autonomous, Some(autonomous));
    }
}
