use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared};
use tokio::sync::Semaphore;

use crate::daemon::McpLoginSupport;
use crate::mcp_oauth::{self, OAuthError, OAuthHttp};
use crate::session::mcp::mcp_auth::McpAuthKeyId;

const KNOWN_TTL_SECS: u64 = 3600;
const UNKNOWN_TTL_SECS: u64 = 300;
const REFRESH_GAP_SECS: u64 = 1;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PARALLEL: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeReason {
    NotChecked,
    Pending,
    Timeout,
    Unreachable,
    BlockedUrl,
    NoMetadata,
    UnexpectedResponse,
    StoreUnreadable,
}

impl ProbeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotChecked => "not_checked",
            Self::Pending => "pending",
            Self::Timeout => "timeout",
            Self::Unreachable => "unreachable",
            Self::BlockedUrl => "blocked_url",
            Self::NoMetadata => "no_metadata",
            Self::UnexpectedResponse => "unexpected_response",
            Self::StoreUnreadable => "store_unreadable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub support: McpLoginSupport,
    pub reason: Option<ProbeReason>,
}

impl Probe {
    fn known(support: McpLoginSupport) -> Self {
        Self {
            support,
            reason: None,
        }
    }

    fn unknown(reason: ProbeReason) -> Self {
        Self {
            support: McpLoginSupport::Unknown,
            reason: Some(reason),
        }
    }

    fn ttl(self) -> u64 {
        match self.support {
            McpLoginSupport::Unknown => UNKNOWN_TTL_SECS,
            _ => KNOWN_TTL_SECS,
        }
    }
}

fn classify(error: OAuthError) -> Probe {
    match error {
        OAuthError::NotProtected => Probe::known(McpLoginSupport::NotRequired),
        OAuthError::InsecureUrl(_) | OAuthError::InvalidUrl(_) => {
            Probe::unknown(ProbeReason::BlockedUrl)
        }
        OAuthError::Http(_) => Probe::unknown(ProbeReason::Unreachable),
        OAuthError::MissingResourceMetadata
        | OAuthError::ResourceMismatch
        | OAuthError::InvalidMetadata(_)
        | OAuthError::InvalidResponse(_)
        | OAuthError::ResponseTooLarge => Probe::unknown(ProbeReason::NoMetadata),
        _ => Probe::unknown(ProbeReason::UnexpectedResponse),
    }
}

type Flight = Shared<BoxFuture<'static, Probe>>;

struct Inner {
    http: OAuthHttp,
    answers: Mutex<HashMap<McpAuthKeyId, (Probe, u64)>>,
    flights: Mutex<HashMap<McpAuthKeyId, Flight>>,
    permits: Semaphore,
}

#[derive(Clone)]
pub struct Probes {
    inner: Arc<Inner>,
}

impl Probes {
    pub fn new(http: OAuthHttp) -> Self {
        Self {
            inner: Arc::new(Inner {
                http,
                answers: Mutex::default(),
                flights: Mutex::default(),
                permits: Semaphore::new(MAX_PARALLEL),
            }),
        }
    }

    pub fn cached(&self, id: &McpAuthKeyId) -> Probe {
        let flights = self
            .inner
            .flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if flights.contains_key(id) {
            return Probe::unknown(ProbeReason::Pending);
        }
        self.inner
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .map_or_else(
                || Probe::unknown(ProbeReason::NotChecked),
                |(probe, _)| *probe,
            )
    }

    pub async fn support(
        &self,
        id: &McpAuthKeyId,
        url: &str,
        now: u64,
        refresh_unknown: bool,
        wait: Duration,
    ) -> Probe {
        let flight = {
            let mut flights = self
                .inner
                .flights
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(probe) = self.inner.fresh(id, now, refresh_unknown) {
                return probe;
            }
            flights
                .entry(id.clone())
                .or_insert_with(|| self.start(id.clone(), url.to_string(), now))
                .clone()
        };
        tokio::time::timeout(wait, flight)
            .await
            .unwrap_or_else(|_| Probe::unknown(ProbeReason::Pending))
    }

    fn start(&self, id: McpAuthKeyId, url: String, now: u64) -> Flight {
        let inner = self.inner.clone();
        let flight = async move {
            let probe = inner.run(&url).await;
            inner
                .answers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id.clone(), (probe, now));
            inner
                .flights
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            probe
        }
        .boxed()
        .shared();
        tokio::spawn(flight.clone().map(|_| ()));
        flight
    }
}

impl Inner {
    fn fresh(&self, id: &McpAuthKeyId, now: u64, refresh_unknown: bool) -> Option<Probe> {
        let answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        let (probe, at) = *answers.get(id)?;
        let age = now.saturating_sub(at);
        let early =
            refresh_unknown && probe.support == McpLoginSupport::Unknown && age >= REFRESH_GAP_SECS;
        (age < probe.ttl() && !early).then_some(probe)
    }

    async fn run(&self, url: &str) -> Probe {
        let Ok(_permit) = self.permits.acquire().await else {
            return Probe::unknown(ProbeReason::Unreachable);
        };
        match tokio::time::timeout(PROBE_TIMEOUT, mcp_oauth::discover(&self.http, url)).await {
            Err(_) => Probe::unknown(ProbeReason::Timeout),
            Ok(Ok(_)) => Probe::known(McpLoginSupport::Required),
            Ok(Err(error)) => classify(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> McpAuthKeyId {
        crate::session::mcp::mcp_auth::McpAuthKey::new(
            &crate::session::mcp::mcp_model::McpProvenance::Global,
            None,
            "docs",
            "https://docs.example.test/mcp",
        )
        .unwrap()
        .id()
    }

    fn stored(probes: &Probes, probe: Probe, at: u64) {
        probes
            .inner
            .answers
            .lock()
            .unwrap()
            .insert(id(), (probe, at));
    }

    #[test]
    fn the_cache_answers_without_probing_and_keeps_old_answers() {
        let probes = Probes::new(mcp_oauth::http_client().unwrap());
        assert_eq!(
            probes.cached(&id()),
            Probe::unknown(ProbeReason::NotChecked)
        );
        let known = Probe::known(McpLoginSupport::Required);
        stored(&probes, known, 0);
        assert_eq!(probes.cached(&id()), known);
    }

    #[tokio::test]
    async fn a_running_probe_reads_as_pending_from_the_cache() {
        let probes = Probes::new(mcp_oauth::http_client().unwrap());
        let held = probes.inner.permits.acquire_many(MAX_PARALLEL as u32).await;
        let waited = probes
            .support(
                &id(),
                "https://docs.example.test/mcp",
                0,
                false,
                Duration::from_millis(10),
            )
            .await;
        assert_eq!(waited, Probe::unknown(ProbeReason::Pending));
        assert_eq!(probes.cached(&id()), Probe::unknown(ProbeReason::Pending));
        drop(held);
    }

    #[test]
    fn freshness_follows_the_answer_and_a_refresh_only_skips_the_wait_for_unknown_ones() {
        let probes = Probes::new(mcp_oauth::http_client().unwrap());
        let known = Probe::known(McpLoginSupport::Required);
        let unknown = Probe::unknown(ProbeReason::Timeout);
        let fresh = |now, refresh| probes.inner.fresh(&id(), now, refresh);

        assert_eq!(fresh(0, false), None);
        stored(&probes, known, 100);
        assert_eq!(fresh(3699, false), Some(known));
        assert_eq!(fresh(3700, false), None);
        assert_eq!(fresh(101, true), Some(known));

        stored(&probes, unknown, 100);
        assert_eq!(fresh(399, false), Some(unknown));
        assert_eq!(fresh(400, false), None);
        assert_eq!(fresh(100, true), Some(unknown), "not twice in one second");
        assert_eq!(fresh(101, true), None);
    }
}
