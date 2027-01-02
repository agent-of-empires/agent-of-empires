//! Background sampler for the diagnostics strip.
//!
//! Sample memory and process counts on a worker thread, outside rendering.
//! When the usage surfaces are visible, also read the Daemon's per-agent usage
//! snapshot through the existing Daemon client boundary: the Daemon owns the
//! recorded usage, which this process's cache never sees.

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};

use crate::process::metrics::{MetricsSampler, MetricsSnapshot};
use crate::process::usage::{AgentUsage, CostWindow, UsageCost};
use crate::session::Instance;
use crate::tui::worker::Worker;

/// What one sample request covers.
#[derive(Debug, Clone)]
pub struct SampleRequest {
    pub instances: Vec<Instance>,
    /// Whether to fetch Daemon-owned usage for the agents.
    pub include_usage: bool,
    pub cost_window: CostWindow,
}

/// One agent's Daemon-reported usage from `/api/system/health`.
#[derive(serde::Deserialize)]
struct DaemonHealth {
    #[serde(default)]
    cost_totals: Vec<UsageCost>,
    #[serde(default)]
    cost_window: CostWindow,
    #[serde(default)]
    agents: Vec<DaemonAgent>,
}

#[derive(serde::Deserialize)]
struct DaemonAgent {
    id: String,
    #[serde(default)]
    usage: Option<AgentUsage>,
}

#[derive(Clone, Default)]
struct DaemonUsage {
    window: CostWindow,
    agents: HashMap<String, AgentUsage>,
    cost_totals: Vec<UsageCost>,
}

async fn fetch_daemon_usage(window: CostWindow) -> Result<DaemonUsage, String> {
    let endpoint = crate::acp::client::locate_daemon()
        .await
        .map_err(|error| error.to_string())?;
    let client = endpoint
        .daemon_client()
        .map_err(|error| error.to_string())?;
    let value = client
        .system_health_for_window(window.as_str())
        .await
        .map_err(|error| error.to_string())?;
    let health: DaemonHealth = serde_json::from_value(value).map_err(|error| error.to_string())?;
    Ok(DaemonUsage {
        window: if health.cost_window == CostWindow::default() && health.cost_totals.is_empty() {
            window
        } else {
            health.cost_window
        },
        agents: health
            .agents
            .into_iter()
            .filter_map(|agent| agent.usage.map(|usage| (agent.id, usage)))
            .collect(),
        cost_totals: health.cost_totals,
    })
}

fn daemon_usage(
    runtime: &mut Option<tokio::runtime::Runtime>,
    window: CostWindow,
) -> Result<DaemonUsage, String> {
    let runtime = match runtime {
        Some(runtime) => runtime,
        None => match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(built) => runtime.insert(built),
            Err(error) => {
                tracing::warn!(
                    target: "tui.metrics",
                    %error,
                    "could not start the usage fetch runtime; showing local usage only"
                );
                return Err(error.to_string());
            }
        },
    };
    runtime.block_on(fetch_daemon_usage(window))
}

/// Background thread that samples system memory + agent counts without blocking
/// the UI.
pub struct MetricsPoller {
    worker: Worker<SampleRequest, MetricsSnapshot>,
}

impl MetricsPoller {
    pub fn new() -> Self {
        let usage_cache: Arc<Mutex<DaemonUsage>> = Default::default();
        let (usage_tx, usage_rx) = mpsc::sync_channel::<CostWindow>(1);
        let fetched = Arc::clone(&usage_cache);
        let _usage_thread = std::thread::Builder::new()
            .name("aoe-usage-fetcher".into())
            .spawn(move || {
                let mut runtime: Option<tokio::runtime::Runtime> = None;
                while let Ok(window) = usage_rx.recv() {
                    match daemon_usage(&mut runtime, window) {
                        // Replace even on an empty result so a pruned or expired
                        // agent does not keep an old cost.
                        Ok(usage) => {
                            *fetched.lock().unwrap_or_else(|p| p.into_inner()) = usage;
                        }
                        Err(error) => tracing::debug!(
                            target: "tui.metrics",
                            %error,
                            "Daemon usage unavailable; keeping the last usage sample"
                        ),
                    }
                }
            })
            .ok();
        let mut sampler = MetricsSampler::default();
        let sampled = Arc::clone(&usage_cache);
        Self {
            worker: Worker::spawn("aoe-metrics-poller", move |request: SampleRequest| {
                let mut snapshot = sampler.sample(&request.instances);
                if request.include_usage {
                    // The health request runs on its own thread; a slow Daemon
                    // never holds up the local CPU/memory sample.
                    if usage_tx.try_send(request.cost_window).is_err() {
                        // A fetch is already queued; reuse the cached usage.
                    }
                    let usage = sampled.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    for agent in &mut snapshot.agents {
                        agent.usage = usage.agents.get(&agent.id).cloned();
                    }
                    snapshot.cost_window = request.cost_window;
                    if usage.window == request.cost_window {
                        snapshot.cost_totals = usage.cost_totals;
                    }
                }
                snapshot
            }),
        }
    }

    /// Request a sample for the given instances (non-blocking).
    pub fn request_refresh(
        &self,
        instances: Vec<Instance>,
        include_usage: bool,
        cost_window: CostWindow,
    ) {
        self.worker.request(SampleRequest {
            instances,
            include_usage,
            cost_window,
        });
    }

    /// Try to receive a completed sample without blocking. Surfaces
    /// `Disconnected` (see [`Worker::try_recv`]) so the caller can clear its
    /// in-flight guard and respawn rather than freeze the strip forever.
    pub fn try_recv_updates(&self) -> Result<MetricsSnapshot, std::sync::mpsc::TryRecvError> {
        self.worker.try_recv()
    }
}

impl Default for MetricsPoller {
    fn default() -> Self {
        Self::new()
    }
}
