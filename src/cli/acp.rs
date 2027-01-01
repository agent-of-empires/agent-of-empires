//! ACP structured-view CLI subcommands.

use anyhow::{Context, Result};
use clap::Subcommand;
use std::future::Future;

use crate::acp::agent_policy::AgentPolicy;
use crate::acp::agent_registry::AgentRegistry;
use crate::acp::command_lookup::{
    command_present, command_present_with, find_in_path, pinned_adapter_block,
};
use crate::acp::event_store::store_bytes;
use crate::acp::install_hints::install_hint_for;
use crate::acp::node;
use crate::acp::resolved_agent::{AcpAgentSource, ResolvedAcpAgent};
use crate::acp::version_probe::{core_pins, AcpLaunches, CorePins, PathLaunch};
use crate::agents::registry_lifecycle;
use crate::daemon::{
    DaemonClientError, PruneHistoryBody, PruneHistoryOutcome, PruneHistoryPlan, PruneHistoryResult,
};
use crate::migrations::progress::format_bytes;

#[derive(Subcommand)]
pub enum AcpCommands {
    /// Verify the structured view can start: Node runtime, configured agents,
    /// provider auth (claude auth login).
    Doctor {
        /// Emit machine-readable JSON instead of a human report.
        #[arg(long)]
        json: bool,
        /// Install ACP adapters now rather than at a Session's first start,
        /// downloading Node if none fits (no global install, no sudo).
        /// Installs every declared adapter, including each plugin's own;
        /// pick others with --adapter.
        #[arg(long)]
        fix: bool,
        /// Agent id, adapter binary, `@aoe:<binary>` for aoe's pinned copy, or
        /// `<plugin_id>:<agent_id>` for one plugin's agent (repeatable). Defaults to
        /// every declared adapter.
        #[arg(long, requires = "fix")]
        adapter: Vec<String>,
        /// Install every pinned adapter aoe bundles with --fix, whether or
        /// not an agent uses it, plus every plugin-declared one.
        #[arg(long, requires = "fix", conflicts_with = "adapter")]
        all_adapters: bool,
    },
    /// List configured agents (claude, pi, etc.).
    Agents,
    /// Check a recorded agent-to-client NDJSON stream (one JSON-RPC frame per
    /// line) against the `_meta.aoe` primitive contract. Exits 1 on any
    /// finding, so a plugin can run it in CI.
    LintStream {
        /// NDJSON file, or `-` for stdin.
        path: String,
        /// Emit findings as JSON instead of a human report.
        #[arg(long)]
        json: bool,
        /// Fail a stream with no `_meta.aoe.proxy` hello.
        #[arg(long)]
        require_hello: bool,
    },
    /// Delete structured view history recorded before a date in every profile, then
    /// shrink the file.
    /// Each session keeps its last two turns and at least its last 1,000 events. A session
    /// AoE never ran a turn in, such as an import, keeps everything.
    Prune {
        /// Delete events recorded before local midnight starting this date (YYYY-MM-DD).
        /// It goes by when AoE recorded an event, so an imported conversation counts
        /// from its import.
        #[arg(long, value_name = "DATE")]
        before: String,
        /// Delete without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Internal: trap for `aoe acp ps`, removed in favour of the unified
    /// `aoe ps --acp`. Redirects rather than 404ing on an unknown subcommand.
    /// Hidden from help.
    #[command(name = "ps", hide = true)]
    Ps {
        /// Swallow any flags the user typed (e.g. `--json`) so the trap fires
        /// instead of clap erroring on an unexpected argument.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Stop an agent worker and settle its owned native processes.
    /// Unlike `aoe serve --stop`, this ends the worker rather than detaching.
    Stop {
        /// Exact Session id. Stops through the Daemon, with no local fallback.
        /// Refuses if the Daemon cannot verify and take ownership of the exact worker.
        /// The stop continues if the CLI disconnects, but forced Daemon exit can interrupt it.
        /// Renaming or deleting the worker's profile waits while the stop settles.
        /// A profile request can time out after 15 seconds and still run later on the Daemon.
        /// Check its outcome before retrying.
        /// Mutually exclusive with `--all`.
        session: Option<String>,
        /// Stop every running agent worker.
        #[arg(long, conflicts_with = "session")]
        all: bool,
        /// Seconds to wait after SIGTERM before escalating to SIGKILL.
        #[arg(long, default_value = "5")]
        timeout_secs: u64,
    },
    /// Retire unprovable worker ownership after external shutdown confirmation.
    Recover {
        /// Session whose ownership evidence to retire.
        session: String,
        /// Confirm native processes are stopped for an identifiable missing-route Prime record.
        #[arg(
            long,
            required_unless_present = "confirm_worker_stopped",
            conflicts_with = "confirm_worker_stopped"
        )]
        confirm_prime_stopped: bool,
        /// Confirm the original runner and all host/container native processes are stopped.
        /// Accepts malformed, unattested legacy, or externally settled orphan records.
        #[arg(
            long,
            required_unless_present = "confirm_prime_stopped",
            conflicts_with = "confirm_prime_stopped"
        )]
        confirm_worker_stopped: bool,
    },
    /// Stop a Worker without a grace period through the selected Daemon.
    Kill {
        /// Exact Session ID. Marks the Session Stopped and drops prompts still queued in the Worker.
        session: String,
    },
    /// Tail the runner's log file for an agent session.
    Logs {
        /// Session id whose worker logs to tail.
        #[arg(long)]
        session: Option<String>,
        /// Follow new lines as they arrive.
        #[arg(long)]
        follow: bool,
    },
    /// Restart a worker, or start a stopped one through `aoe serve`.
    Restart {
        /// Session id whose worker to restart.
        session: String,
    },
    /// Print the persisted transcript for an agent session.
    ///
    /// By default prints a readable transcript: streamed agent chunks joined
    /// into whole messages, user prompts, and one line per tool call.
    History {
        /// Acp session id.
        session: String,
        /// Skip events at or below this seq.
        #[arg(long, default_value = "0")]
        since: u64,
        /// Emit raw frames as JSON (one frame per line).
        #[arg(long)]
        json: bool,
        /// Only the last N transcript entries (after `--role` filtering).
        #[arg(long, value_name = "N", conflicts_with = "json")]
        last: Option<usize>,
        /// Only entries from these roles (comma-separated).
        #[arg(long, value_enum, value_delimiter = ',', conflicts_with = "json")]
        role: Vec<super::acp_history::Role>,
    },
    /// Print live status for an agent session: highest/lowest seq, and
    /// whether the on-disk retention window has truncated history.
    Status {
        /// Acp session id.
        session: String,
        /// Emit machine-readable JSON instead of a human report.
        #[arg(long)]
        json: bool,
    },
    /// Send a prompt to an agent session's agent.
    Prompt {
        /// Acp session id.
        session: String,
        /// Prompt text. Pass `-` to read from stdin.
        text: String,
    },
    /// Set a config option (model, mode, effort, ...) on a running agent
    /// session. The agent's own option id is the config id, e.g.
    /// `reasoning_effort`. A rejection by the agent is reported in the
    /// session's event stream, not here.
    SetOption {
        /// Acp session id.
        session: String,
        /// Config option id as advertised by the agent.
        config_id: String,
        /// Value to select.
        value: String,
    },
    /// Resolve a pending approval (default: allow). Use --always for a
    /// session-scoped allow-list entry, --deny to refuse the request, and
    /// --option to answer a request that lists choices.
    Approve {
        /// Acp session id.
        session: String,
        /// Approval nonce, as printed in the pending-approval banner.
        nonce: String,
        /// Allow this kind of operation for the rest of the session.
        #[arg(long, conflicts_with_all = ["deny", "option"])]
        always: bool,
        /// Refuse the request.
        #[arg(long, conflicts_with = "option")]
        deny: bool,
        /// Answer with this option id, from the request's option list. An
        /// id the request never offered cancels it instead.
        #[arg(long, value_name = "ID")]
        option: Option<String>,
    },
    /// Cancel the in-flight prompt for an agent session.
    Cancel {
        /// Acp session id.
        session: String,
        /// Cancel only if the turn that began at this event seq is still
        /// running (the `turn_seq` of the session state); otherwise exit
        /// nonzero and change nothing. The Daemon checks the turn before
        /// it forwards the cancel, so a turn that ends and is replaced
        /// during that write can still receive it.
        #[arg(long, value_name = "SEQ")]
        if_turn_seq: Option<u64>,
    },
    /// Stream the agent broadcast for a session to stdout as JSON
    /// lines (one frame per line). Press Ctrl-C to stop.
    Tail {
        /// Acp session id.
        session: String,
        /// Start at this seq (default 0 = full replay then live).
        #[arg(long, default_value = "0")]
        since: u64,
    },
    /// Open the TUI structured view directly for a known session id.
    /// Combine with `AOE_DAEMON_URL` (+ `AOE_DAEMON_TOKEN`, or
    /// `AOE_DAEMON_PASSPHRASE` against a `--auth=passphrase` daemon) to
    /// attach across machines without going through the home session list.
    Attach {
        /// Acp session id.
        session: String,
    },
    /// Switch an agent session to a different ACP agent, keeping the
    /// transcript. Valid targets are built-in registry agents and any
    /// custom agent configured in `[session.agent_acp_cmd]`. The new
    /// agent starts fresh; use `aoe acp agents` to list built-in
    /// targets. Handy for returning to claude after a rate-limit handoff
    /// to codex.
    SwitchAgent {
        /// Acp session id.
        session: String,
        /// Registry key or configured custom ACP agent name (e.g.
        /// `claude`, `codex`, `my-custom-bridge`).
        target: String,
        /// Optional model override forwarded to the new agent.
        #[arg(long)]
        model: Option<String>,
    },
    /// Switch a structured session to another account of the same agent,
    /// keeping the conversation. Accounts are tool names with their own
    /// `[session.agent_config_dir]`; the transcript is copied into the new
    /// account's store and the worker resumes it. A session parked on a
    /// rate limit continues with the interrupted prompt. Refuses, changing
    /// nothing, where the swap would start a fresh conversation (not Claude,
    /// no recorded conversation, other agent).
    SwitchAccount {
        /// Acp session id.
        session: String,
        /// Tool name of the target account, as declared in
        /// `[session.agent_config_dir]` (e.g. `claude-b`).
        tool: String,
    },
    /// Re-route a session to another LLM provider its agent declares, such
    /// as Claude's api, bedrock or vertex, keeping the transcript. Refused
    /// mid-turn; once idle the worker restarts and resumes the same
    /// conversation. A provider that refuses the conversation ends the switch
    /// as refused, with a warning and exit status 1. Credentials are not
    /// provisioned by this: the target provider's own variables must already be set on the
    /// host (for example `ANTHROPIC_VERTEX_PROJECT_ID` and `CLOUD_ML_REGION`
    /// for vertex). The session's chosen model resets, because model ids differ
    /// between providers; the adapter's configured default or a pin can still
    /// decide the next one.
    SwitchProvider {
        /// Acp session id.
        session: String,
        /// Provider id to route through; the daemon checks it against the agent.
        provider: String,
        /// Return after startup, without waiting for a real message to confirm access.
        #[arg(long)]
        no_follow: bool,
        /// Emit complete outcome snapshots as NDJSON; diagnostics go to stderr.
        #[arg(long)]
        json: bool,
    },
    /// Inspect a provider-switch outcome without submitting another switch.
    ProviderSwitchOutcome {
        session: String,
        switch_id: String,
        /// Resume observation until confirmed, refused, reset or interrupted. Ctrl-C only detaches.
        #[arg(long)]
        follow: bool,
        /// Emit complete outcome snapshots as NDJSON.
        #[arg(long)]
        json: bool,
    },
}

#[tracing::instrument(target = "cli.acp", skip_all)]
pub async fn run(profile: &str, command: AcpCommands) -> Result<()> {
    match command {
        AcpCommands::Doctor {
            json,
            fix,
            adapter,
            all_adapters,
        } => doctor(profile, json, fix, adapter, all_adapters).await,
        AcpCommands::Agents => agents(),
        AcpCommands::Prune { before, yes } => prune(&before, yes).await,
        AcpCommands::LintStream {
            path,
            json,
            require_hello,
        } => lint_stream(&path, json, require_hello),
        AcpCommands::Ps { .. } => ps_trap(),
        AcpCommands::Stop {
            session,
            all,
            timeout_secs,
        } => match (session, all) {
            (Some(id), false) => shut_down_worker(&id, WorkerShutdown::Stop { timeout_secs }).await,
            (None, true) => stop_all_from_cli(timeout_secs).await,
            _ => anyhow::bail!("aoe acp stop requires <session> or --all"),
        },
        AcpCommands::Recover {
            session,
            confirm_prime_stopped,
            confirm_worker_stopped,
        } => recover(&session, confirm_prime_stopped, confirm_worker_stopped),
        AcpCommands::Kill { session } => shut_down_worker(&session, WorkerShutdown::Kill).await,
        AcpCommands::Logs { session, follow } => logs(session, follow),
        AcpCommands::Restart { session } => restart(&session).await,
        AcpCommands::History {
            session,
            since,
            json,
            last,
            role,
        } => history(&session, since, json, last, &role).await,
        AcpCommands::Status { session, json } => status(&session, json).await,
        AcpCommands::Prompt { session, text } => prompt(&session, &text).await,
        AcpCommands::SetOption {
            session,
            config_id,
            value,
        } => set_option(&session, &config_id, &value).await,
        AcpCommands::Approve {
            session,
            nonce,
            always,
            deny,
            option,
        } => approve(&session, &nonce, always, deny, option).await,
        AcpCommands::Cancel {
            session,
            if_turn_seq,
        } => cancel(&session, if_turn_seq).await,
        AcpCommands::Tail { session, since } => tail(&session, since).await,
        AcpCommands::Attach { session } => attach(&session).await,
        AcpCommands::SwitchAgent {
            session,
            target,
            model,
        } => switch_agent(&session, &target, model.as_deref()).await,
        AcpCommands::SwitchAccount { session, tool } => switch_account(&session, &tool).await,
        AcpCommands::SwitchProvider {
            session,
            provider,
            no_follow,
            json,
        } => switch_provider(&session, &provider, no_follow, json).await,
        AcpCommands::ProviderSwitchOutcome {
            session,
            switch_id,
            follow,
            json,
        } => {
            let endpoint = require_daemon().await?;
            let client = HttpClient::new(endpoint.clone())?;
            let outcome = client
                .provider_switch_outcome(&session, &switch_id)
                .await
                .map_err(map_http)?;
            observe_provider_switch(&endpoint, &client, outcome, follow, json).await
        }
    }
}

/// Epoch milliseconds of the local midnight that starts `date`, in the zone of `now`.
fn prune_before_ms(date: &str, now: &jiff::ZonedDateTime) -> Result<i64> {
    let midnight = jiff::civil::Date::strptime("%Y-%m-%d", date)
        .and_then(|day| day.to_zoned_datetime(now.time_zone().clone()))
        .map_err(|_| {
            anyhow::anyhow!("`{date}` is not a date. Use YYYY-MM-DD, for example 2026-01-31.")
        })?;
    anyhow::ensure!(
        midnight.timestamp() <= now.timestamp(),
        "{date} is in the future. Pick today or an earlier date."
    );
    Ok(midnight.timestamp().as_millisecond())
}

async fn prune(before: &str, yes: bool) -> Result<()> {
    let before_ms = prune_before_ms(before, &jiff::ZonedDateTime::now())?;
    let (daemon, info) =
        super::maintenance_daemon("history pruning", |info| info.cli_acp_prune).await?;
    let body = PruneHistoryBody { before_ms };
    eprintln!("Checking the stored history...");
    let plan = daemon
        .plan_prune_history(&body, &info.epoch)
        .await
        .map_err(prune_plan_error)?;
    let Some((warning, question)) = prune_question(&plan, before) else {
        println!("There is nothing to delete before {before}.");
        return Ok(());
    };
    println!("{warning}");
    if !yes
        && !super::plugin::confirm(
            question,
            "Nothing was deleted. AoE can't ask here because this is not a terminal; re-run with --yes to go ahead.",
        )?
    {
        println!("Nothing was deleted.");
        return Ok(());
    }
    eprintln!("Working. A large file can take a few minutes.");
    let outcome = daemon
        .apply_prune_history(&body, &info.epoch)
        .await
        .map_err(prune_apply_error)?;
    report_prune(&outcome)
}

fn counted(count: u64, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    let digits = count.to_string();
    let groups: Vec<&str> = digits
        .as_bytes()
        .rchunks(3)
        .rev()
        .map(|group| std::str::from_utf8(group).expect("ASCII digits"))
        .collect();
    format!("{} {noun}{plural}", groups.join(","))
}

/// Above what the write-ahead log of a healthy store may hold.
const WORTH_SHRINKING: u64 = 32 * 1024 * 1024;

fn prune_question(plan: &PruneHistoryPlan, before: &str) -> Option<(String, &'static str)> {
    let size = format_bytes(plan.store_bytes);
    if plan.events > 0 {
        let warning = format!(
            "This deletes about {} in {}, recorded before {before}, across every profile.\n\
             Each session keeps its last two turns and at least its last 1,000 events.\n\
             The history file is {size} now. This can't be undone.\n\
             AoE may pause for every session while the file shrinks.",
            counted(plan.events, "event"),
            counted(plan.sessions, "session"),
        );
        return Some((warning, "Delete this history?"));
    }
    if plan.unused_bytes < WORTH_SHRINKING {
        return None;
    }
    let warning = format!(
        "There is no history to delete before {before}, but the history file can shrink by about {}.\n\
         It is {size} now. AoE may pause for every session while it shrinks.",
        format_bytes(plan.unused_bytes),
    );
    Some((warning, "Shrink the file?"))
}

fn report_prune(outcome: &PruneHistoryOutcome) -> Result<()> {
    let events = counted(outcome.events, "event");
    let deleted = match outcome.events {
        0 => String::new(),
        _ => format!(
            "Deleted {events} from {}. ",
            counted(outcome.sessions, "session")
        ),
    };
    match outcome.result {
        PruneHistoryResult::Shrunk => {
            println!(
                "{deleted}The history file went from {} to {}.",
                format_bytes(outcome.bytes_before),
                format_bytes(outcome.bytes_after),
            );
            Ok(())
        }
        PruneHistoryResult::NotShrunk => anyhow::bail!(
            "{deleted}The history file could not be shrunk. There may not be enough free disk space, or something is still reading it. Run the command again."
        ),
        PruneHistoryResult::DeleteFailed => anyhow::bail!(
            "Deleted {events}, then stopped on an error. The rest is untouched, and running the command again is safe. See the Daemon's log for the cause."
        ),
    }
}

fn prune_plan_error(error: DaemonClientError) -> anyhow::Error {
    let failed = match &error {
        DaemonClientError::Timeout => true,
        DaemonClientError::Status { status, .. } => status.is_server_error(),
        _ => false,
    };
    if failed {
        anyhow::anyhow!(
            "AoE could not check how much history can be deleted. Nothing was deleted. Check the Daemon's log, then run the command again."
        )
    } else {
        super::maintenance_preview_error(error)
    }
}

fn prune_apply_error(error: DaemonClientError) -> anyhow::Error {
    if super::maintenance_outcome_uncertain(&error) {
        return anyhow::anyhow!("{}", super::terminal_text(&error.to_string())).context(
            "The result is unknown: history may or may not have been deleted. Running the command again is safe.",
        );
    }
    super::maintenance_apply_error(error)
}

#[derive(Debug, serde::Serialize)]
struct DoctorReport {
    node: NodeStatus,
    agents: Vec<AgentDoctorEntry>,
    plugin_adapters: Vec<PluginAdapterEntry>,
    event_store: EventStoreSize,
    overall: &'static str,
}

#[derive(Debug, serde::Serialize)]
struct EventStoreSize {
    bytes: u64,
    large: bool,
}

const LARGE_EVENT_STORE: u64 = 1024 * 1024 * 1024;

fn event_store_size(app_dir: Option<&std::path::Path>) -> EventStoreSize {
    let bytes = app_dir.map_or(0, |dir| store_bytes(&dir.join("acp_events.db")));
    EventStoreSize {
        bytes,
        large: bytes >= LARGE_EVENT_STORE,
    }
}

#[derive(Debug, serde::Serialize)]
struct NodeStatus {
    found: bool,
    path: Option<String>,
    version: Option<String>,
    meets_minimum: Option<bool>,
}

#[derive(Debug, serde::Serialize)]
struct PluginAdapterEntry {
    plugin_id: String,
    binary: String,
    installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    install_command: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct AgentDoctorEntry {
    name: String,
    source: String,
    command_present: bool,
    description: String,
    #[serde(skip_serializing_if = "crate::agents::AgentLifecycle::is_active")]
    lifecycle: crate::agents::AgentLifecycle,
    #[serde(skip_serializing_if = "Option::is_none")]
    version_issue: Option<AgentVersionIssue>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    maybe_too_old: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    problems: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    install_hint: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct AgentVersionIssue {
    reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    install_command: Option<String>,
}

fn path_install_hint(command: &str) -> Option<&'static str> {
    install_hint_for(command.split('/').next_back().unwrap_or(command))
}

/// The lowest version a session accepts for `row`, and the plugin that declared it.
fn required_version(row: &ResolvedAcpAgent) -> Option<(semver::Version, Option<&str>)> {
    let declared = row
        .proxy
        .as_ref()
        .and_then(|proxy| Some((&proxy.plugin_id, proxy.adapter.as_ref()?)));
    match declared {
        Some((plugin, compat)) => Some((compat.min_version.clone()?, Some(plugin))),
        None => {
            let expected = crate::acp::agent_compat::ExpectedAgent::from_command(&row.spec.command);
            Some((expected.min_version()?, None))
        }
    }
}

/// Whether the plugin's declared minimum may be for a program its arguments pick, as in
/// `npx <package>`, and not for the command itself.
fn args_may_pick_adapter(row: &ResolvedAcpAgent) -> bool {
    !row.spec.args.is_empty()
        && row.proxy.as_ref().is_some_and(|proxy| {
            let bundled_args = proxy.bundled.as_ref().map(|bundled| &bundled.args);
            proxy.adapter.is_some() && bundled_args != Some(&row.spec.args)
        })
}

/// The version a session runs of `adapter`, unknown for one of aoe's not in `core_pins`.
fn pinned_version(
    adapter: &crate::acp::adapters::AdapterRef,
    core_pins: &CorePins,
) -> Option<semver::Version> {
    use crate::acp::adapters::AdapterRef;
    match adapter {
        AdapterRef::Plugin(a) => semver::Version::parse(&a.upstream_pin).ok(),
        AdapterRef::Core(binary) => core_pins.get(*binary).cloned(),
    }
}

/// Whether `config` gives every session variables the version probe doesn't use, so the
/// session may run another copy.
fn config_may_change_copy(config: &crate::session::Config) -> bool {
    config.session.inherit_host_environment
        || !config.host_hooks.before_session.is_empty()
        || !config.environment.is_empty()
}

/// What this host's running Daemon launches: `None` without a Daemon, empty when it doesn't
/// answer or predates the route.
async fn daemon_launches() -> Option<AcpLaunches> {
    use crate::daemon::status::{daemon_status, DaemonStatus};
    if matches!(daemon_status(), DaemonStatus::Absent) {
        return None;
    }
    let launches = async {
        let endpoint = crate::acp::client::discovery::discover_local().ok()?;
        HttpClient::new(endpoint).ok()?.acp_launches().await.ok()
    };
    Some(launches.await.unwrap_or_default())
}

/// Whether a session looks up `row` and its helpers as doctor's probe does, with no variable
/// the probe lacks. A Daemon started later inherits this shell, so without one this process
/// answers.
fn probe_matches_launch(row: &ResolvedAcpAgent, daemon: Option<&AcpLaunches>) -> bool {
    let Some(here) = PathLaunch::of(&row.spec) else {
        return false;
    };
    daemon
        .map_or(Some(&here), |launches| launches.path_tools.get(&row.id))
        .is_some_and(|there| !there.env_beyond_probe && here.same_lookup(there))
}

/// What `row` runs for each agent name `policy` allows and `config` still sends to it, and
/// whether that launch exports an `agent_config_dir`. Empty when no name launches the row.
fn launches(
    registry: &AgentRegistry,
    config: &crate::session::Config,
    policy: &AgentPolicy,
    row: &ResolvedAcpAgent,
) -> Vec<(crate::acp::agent_registry::AgentSpec, bool)> {
    use crate::acp::supervisor::{
        apply_agent_command_override, apply_declared_config_dir, command_override_for_spawn,
    };
    let session = &config.session;
    let command_override = row
        .paired_tool
        .as_deref()
        .and_then(|tool| command_override_for_spawn(tool, &session.resolve_tool_command(tool)));
    let tool = row.paired_tool.as_deref().unwrap_or(&row.id);
    let own = row.launch_names().map(|name| (tool, name));
    let custom = session
        .agent_detect_as
        .keys()
        .map(|name| (name.as_str(), name.as_str()));
    own.chain(custom)
        .filter(|(_, name)| {
            policy.allows(name)
                && registry
                    .launched_row(name, session)
                    .is_some_and(|launched| launched.id == row.id)
        })
        .map(|(tool, name)| {
            let base = match registry.get(name) {
                Some(_) => None,
                None => registry.inherited_base(name, &session.agent_detect_as),
            };
            let mut exported = Vec::new();
            apply_declared_config_dir(
                &mut exported,
                config,
                tool,
                name,
                base.as_deref().unwrap_or(name),
            );
            let mut spec = row.spec.clone();
            if let Some(command_override) = &command_override {
                // A malformed command leaves the spec as it is; the session reports it.
                _ = apply_agent_command_override(name, true, command_override, &mut spec);
            }
            (spec, !exported.is_empty())
        })
        .collect()
}

/// [`version_verdict`] for `row` under `config`, probing the command when its version counts.
async fn check_version(
    registry: &AgentRegistry,
    config: &crate::session::Config,
    policy: &AgentPolicy,
    daemon: Option<&AcpLaunches>,
    row: &ResolvedAcpAgent,
    command_present: bool,
) -> VersionCheck {
    let required = required_version(row);
    let launched = launches(registry, config, policy, row);
    if launched.is_empty() {
        let note = required.map(|(min, _)| {
            format!("your config's `agent_acp_cmd`, `agent_detect_as` or `allowed_agents` keeps sessions from running this agent, so doctor doesn't check >={min}")
        });
        return VersionCheck::noted(note.into_iter().collect());
    }
    let pinned = row.spec.adapter_ref().is_some();
    let probed = command_present && !pinned && required.is_some() && !args_may_pick_adapter(row);
    let probe = if probed {
        Some(crate::acp::version_probe::probe_binary_version(&row.spec.command).await)
    } else {
        None
    };
    let runs_checked_copy = launched.iter().any(|(spec, has_config_dir)| {
        spec.command == row.spec.command
            && (pinned || spec.args == row.spec.args && !has_config_dir)
    });
    let provisional = !runs_checked_copy
        || !pinned && (config_may_change_copy(config) || !probe_matches_launch(row, daemon));
    let core_pins = daemon.map_or_else(core_pins, |launches| launches.core_pins.clone());
    version_verdict(
        row,
        command_present,
        &core_pins,
        provisional,
        probe.as_ref(),
    )
}

#[derive(Debug, Default)]
struct VersionCheck {
    issue: Option<AgentVersionIssue>,
    notes: Vec<String>,
    /// The version found is too old, but a session may run another copy.
    maybe_too_old: bool,
}

impl VersionCheck {
    fn noted(notes: Vec<String>) -> Self {
        Self {
            notes,
            ..Default::default()
        }
    }
}

/// The version issue and handshake-only notes for `row`. `probe` is for a tool the user
/// installs; a pinned copy is judged by its pin. `provisional` means a session may run
/// another copy.
fn version_verdict(
    row: &ResolvedAcpAgent,
    command_present: bool,
    core_pins: &CorePins,
    provisional: bool,
    probe: Option<&crate::acp::version_probe::ProbeStatus>,
) -> VersionCheck {
    use crate::acp::acp_client::ProxyFailurePolicy;
    use crate::acp::adapters::AdapterRef;
    use crate::acp::version_probe::ProbeStatus;

    let mut notes: Vec<String> = row
        .proxy
        .as_ref()
        .and_then(|proxy| proxy.adapter.as_ref()?.expected_agent_name.as_ref())
        .map(|name| format!("agent name `{name}` is only checked at a session's handshake"))
        .into_iter()
        .collect();
    let Some((min, plugin)) = required_version(row) else {
        return VersionCheck::noted(notes);
    };
    let fallback = row
        .proxy
        .as_ref()
        .filter(|proxy| command_present && proxy.failure_policy == ProxyFailurePolicy::NeutralBoot)
        .and_then(|proxy| proxy.bundled.as_ref());
    let requires = match (plugin, fallback) {
        (Some(plugin), Some(bundled)) => format!(
            "plugin {plugin} requires >={min}, so sessions fall back to aoe's `{}` agent",
            bundled.command
        ),
        (Some(plugin), None) => format!("plugin {plugin} requires >={min}"),
        (None, _) => format!("requires >={min}"),
    };
    let too_old = |version: &semver::Version| version.cmp_precedence(&min).is_lt();

    if let Some(adapter) = row.spec.adapter_ref() {
        if provisional {
            notes.push(format!(
                "a session of `{}` runs a configured command, not the pinned `{}`; only its handshake checks >={min}",
                row.paired_tool.as_deref().unwrap_or(&row.id),
                row.spec.command
            ));
            return VersionCheck::noted(notes);
        }
        let (owner, remedy) = match adapter {
            AdapterRef::Plugin(_) => ("the plugin's", "the plugin needs an update"),
            AdapterRef::Core(_) => (
                "aoe's",
                "update aoe and restart its Daemon if one runs, or use a plugin version that supports this one",
            ),
        };
        let version = pinned_version(&adapter, core_pins);
        if version.is_none() && command_present {
            notes.push(format!(
                "a session may run a prebuilt copy, or a running Daemon didn't say which version it runs; only a session's handshake checks >={min}"
            ));
        }
        let issue = version.filter(too_old).map(|version| AgentVersionIssue {
            reason: format!("{owner} pinned version {version}; {requires}; {remedy}"),
            install_command: None,
        });
        return VersionCheck {
            issue,
            notes,
            maybe_too_old: false,
        };
    }

    if args_may_pick_adapter(row) {
        if command_present {
            notes.push(format!(
                "`{} --version` may not be the adapter's version, because the plugin passes it arguments; only a session's handshake checks >={min}",
                row.spec.command
            ));
        }
        return VersionCheck::noted(notes);
    }

    let maybe_too_old =
        provisional && matches!(probe, Some(ProbeStatus::Version { parsed }) if too_old(parsed));
    let reason = match probe {
        None | Some(ProbeStatus::Missing) => None,
        Some(ProbeStatus::Version { parsed }) if !provisional => {
            too_old(parsed).then(|| format!("installed {parsed}; {requires}"))
        }
        Some(inconclusive) => {
            let why = match inconclusive {
                ProbeStatus::Version { parsed } => format!("reported {parsed}"),
                ProbeStatus::Unparseable { raw } => {
                    format!("reported an unparseable version `{raw}`")
                }
                ProbeStatus::Failed { message } => format!("version probe failed: {message}"),
                _ => "version probe timed out".to_string(),
            };
            if provisional {
                notes.push(format!(
                    "{why}, but your config, a plugin, an exported variable, a relative folder on `PATH`, or a running Daemon with another `PATH`, home or `XDG_*` folder, or an older aoe may make a session run another copy; only its handshake checks >={min}"
                ));
                None
            } else if plugin.is_some() {
                notes.push(format!("{why}; only a session's handshake checks >={min}"));
                None
            } else {
                Some(why)
            }
        }
    };
    let issue = reason.map(|reason| AgentVersionIssue {
        reason,
        install_command: path_install_hint(&row.spec.command).map(str::to_string),
    });
    VersionCheck {
        issue,
        notes,
        maybe_too_old,
    }
}

/// What a row whose command is missing says about getting it.
fn install_hint(row: &ResolvedAcpAgent, config: &crate::session::Config) -> Option<String> {
    if let Some(adapter) = row.spec.adapter_ref() {
        return pinned_adapter_block(&adapter, config);
    }
    Some(match path_install_hint(&row.spec.command) {
        Some(hint) => format!("install: {hint}"),
        None => format!("aoe has no install command for `{}`", row.spec.command),
    })
}

/// The bundled adapter core owns for `row`, never a plugin's own copy under the same name.
fn bundled_owner(row: &ResolvedAcpAgent) -> Option<&'static crate::acp::adapters::BundledAdapter> {
    match row.spec.adapter_ref()? {
        crate::acp::adapters::AdapterRef::Core(binary) => crate::acp::adapters::lookup(binary),
        crate::acp::adapters::AdapterRef::Plugin(_) => None,
    }
}

/// The adapters `--fix` installs: aoe's bundled ones and the ones plugins declare.
/// `resolve` maps a requested name to its row, as `AgentRegistry::resolved` does.
fn fix_plan<'a>(
    rows: &[&'a ResolvedAcpAgent],
    resolve: impl Fn(&str) -> Option<&'a ResolvedAcpAgent>,
    requested: &[String],
    all: bool,
) -> Result<Vec<crate::acp::adapters::AdapterRef>, String> {
    use crate::acp::adapters;
    let everything = all || requested.is_empty();
    let resolve = |n: &str| {
        let plugin_row = n.split_once(':').and_then(|(plugin, agent)| {
            rows.iter().copied().find(|r| {
                r.spec
                    .plugin_adapter
                    .as_ref()
                    .is_some_and(|a| a.plugin_id == plugin && a.agent_id == agent)
            })
        });
        plugin_row.or_else(|| resolve(n))
    };
    let find = |n: &str| resolve(n).or_else(|| rows.iter().copied().find(|r| r.spec.command == n));
    let unknown: Vec<String> = requested
        .iter()
        .filter(|n| {
            !adapters::is_bundled(n) && adapters::core_selector(n).is_none() && find(n).is_none()
        })
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "Unknown adapter(s): {}. Use an agent id ({}) or one of: {}.",
            unknown.join(", "),
            rows.iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            adapters::BUNDLED_ADAPTERS
                .iter()
                .map(|a| a.binary)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for n in requested.iter().filter(|n| adapters::is_bundled(n)) {
        if let Some(row) = resolve(n).filter(|r| bundled_owner(r).is_none()) {
            return Err(format!(
                "`{n}` is a bundled adapter and also names agent {}, which runs `{}`. Use the agent id, or `{}{n}` for aoe's copy.",
                row.id, row.spec.command, adapters::CORE_SELECTOR_PREFIX
            ));
        }
    }
    let selected: Vec<&ResolvedAcpAgent> = if everything {
        rows.to_vec()
    } else {
        requested
            .iter()
            .filter_map(|n| resolve(n).or_else(|| find(n).filter(|_| !adapters::is_bundled(n))))
            .collect()
    };
    let mut install: Vec<adapters::AdapterRef> = if all {
        adapters::BUNDLED_ADAPTERS
            .iter()
            .map(|a| adapters::AdapterRef::Core(a.binary))
            .collect()
    } else if requested.is_empty() {
        Vec::new()
    } else {
        requested
            .iter()
            .filter_map(|n| {
                adapters::lookup(n)
                    .or_else(|| adapters::core_selector(n))
                    .map(|a| adapters::AdapterRef::Core(a.binary))
            })
            .collect()
    };
    install.extend(selected.iter().filter_map(|row| row.spec.adapter_ref()));
    let mut seen = Vec::new();
    install.retain(|a| {
        let new = !seen.contains(a);
        if new {
            seen.push(a.clone());
        }
        new
    });
    Ok(install)
}

/// Failures a row carries before any process runs.
fn row_problems(row: &ResolvedAcpAgent) -> Vec<String> {
    row.unavailable.iter().cloned().collect()
}

fn source_label(row: &ResolvedAcpAgent) -> String {
    match &row.source {
        AcpAgentSource::Builtin => "builtin".to_string(),
        AcpAgentSource::Plugin { plugin_id } => format!("plugin {plugin_id}"),
    }
}

/// Install each named adapter into `app_dir`, downloading Node when none fits.
/// Shared by `doctor --fix` and `aoe setup`. Returns whether every install succeeded.
pub(crate) async fn install_adapters(
    app_dir: &std::path::Path,
    wanted: &[crate::acp::adapters::AdapterRef],
) -> bool {
    use crate::acp::adapters::AdapterRef;
    let prebuilt = crate::acp::adapters::prebuilt_dir();
    if let Some(dir) = &prebuilt {
        println!(
            "AOE_ACP_ADAPTERS_DIR is set, so aoe runs its pinned adapters from {} and installs none of core's.",
            dir.display()
        );
    }
    let mut all_installed = true;
    for adapter in wanted {
        if prebuilt.is_some() && matches!(adapter, AdapterRef::Core(_)) {
            continue;
        }
        match adapter {
            AdapterRef::Core(_) => println!("Installing aoe's pinned {adapter}..."),
            AdapterRef::Plugin(_) => println!("Installing {adapter}..."),
        }
        match crate::acp::adapters::ensure(app_dir, adapter, None).await {
            Ok(()) => println!("{adapter} ready."),
            Err(e) => {
                println!("{adapter} install failed: {e}");
                all_installed = false;
            }
        }
    }
    all_installed
}

async fn doctor_entry(
    registry: &AgentRegistry,
    config: &crate::session::Config,
    policy: &AgentPolicy,
    daemon: Option<&AcpLaunches>,
    row: &ResolvedAcpAgent,
) -> AgentDoctorEntry {
    let command_present = command_present_with(&row.spec, || config);
    let version = check_version(registry, config, policy, daemon, row, command_present).await;
    AgentDoctorEntry {
        lifecycle: registry_lifecycle(&row.id),
        name: row.id.clone(),
        source: source_label(row),
        command_present,
        description: row.spec.description.clone(),
        version_issue: version.issue,
        maybe_too_old: version.maybe_too_old,
        problems: row_problems(row),
        notes: version.notes,
        install_hint: (!command_present)
            .then(|| install_hint(row, config))
            .flatten(),
    }
}

async fn doctor(
    profile: &str,
    json: bool,
    fix: bool,
    adapter: Vec<String>,
    all_adapters: bool,
) -> Result<()> {
    let mut install_failed = false;
    let registry = AgentRegistry::with_defaults();
    let mut rows: Vec<&ResolvedAcpAgent> = registry.agents.values().collect();
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    if fix {
        let install = fix_plan(&rows, |n| registry.resolved(n), &adapter, all_adapters)
            .map_err(anyhow::Error::msg)?;
        match crate::session::get_app_dir() {
            Err(e) => println!(
                "Cannot resolve the app data dir ({e}); skipping the Node and adapter install."
            ),
            Ok(app_dir) => install_failed = !install_adapters(&app_dir, &install).await,
        }
    }

    let node_status = check_node();
    let config = crate::session::config::profile_config::resolve_config_or_warn(
        &crate::session::config::effective_profile(profile),
    );
    let policy = AgentPolicy::load();
    let daemon = daemon_launches().await;
    let mut agent_entries: Vec<AgentDoctorEntry> = Vec::new();
    for row in &rows {
        agent_entries.push(doctor_entry(&registry, &config, &policy, daemon.as_ref(), row).await);
    }

    let any_agent_ok = agent_entries
        .iter()
        .any(|e| e.command_present && e.problems.is_empty());
    let any_version_issue = agent_entries
        .iter()
        .any(|e| e.version_issue.is_some() || !e.problems.is_empty());
    let node_ok = node_status.meets_minimum.unwrap_or(false);
    let overall = match overall_status(node_ok, any_agent_ok, any_version_issue) {
        "ok" if install_failed => "partial",
        status => status,
    };
    let app_dir = crate::session::get_app_dir().ok();
    let plugin_adapters = rows
        .iter()
        .zip(&agent_entries)
        .filter_map(|(row, entry)| {
            let adapter = row.spec.adapter_ref()?;
            let crate::acp::adapters::AdapterRef::Plugin(a) = &adapter else {
                return None;
            };
            let installed = app_dir
                .as_deref()
                .is_some_and(|dir| adapter.installed_bin(dir).is_some());
            Some(PluginAdapterEntry {
                plugin_id: a.plugin_id.clone(),
                binary: a.binary.clone(),
                installed,
                install_command: (!installed && entry.command_present)
                    .then(|| adapter.install_command()),
            })
        })
        .collect();
    let report = DoctorReport {
        node: node_status,
        agents: agent_entries,
        plugin_adapters,
        event_store: event_store_size(app_dir.as_deref()),
        overall,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        exit_unless_ok(overall);
        return Ok(());
    }

    println!("ACP doctor");
    println!("======================");
    println!();
    println!("The structured view is the ACP-based structured rendering. It is the default");
    println!("in the web dashboard; `aoe add` and the TUI default to the terminal view.");
    println!("Pass --structured-view or --agent to opt a CLI session in (or flip a session");
    println!("from the session view).");
    println!();
    let node = &report.node;
    let node_mark = if node.meets_minimum.unwrap_or(false) {
        "[OK]"
    } else {
        "[!! ]"
    };
    println!(
        "{} Node runtime  {}",
        node_mark,
        node.version.as_deref().unwrap_or("not found"),
    );
    if let Some(path) = &node.path {
        println!("    path: {}", path);
    }
    println!();
    println!("Configured agents:");
    for entry in &report.agents {
        let mark = agent_mark(entry);
        println!(
            "{} {}  [{}]  ({})",
            mark, entry.name, entry.source, entry.description
        );
        for problem in &entry.problems {
            println!("    [!! ] {problem}");
        }
        if let Some(notice) = entry.lifecycle.notice() {
            println!("{}", crate::cli::lifecycle_notice_line("    ", &notice));
        }
        if let Some(hint) = &entry.install_hint {
            println!("    {hint}");
        }
        if let Some(issue) = &entry.version_issue {
            println!("    {}", issue.reason);
            if let Some(command) = &issue.install_command {
                println!("    install: {command}");
            }
        }
        for note in &entry.notes {
            println!("    {note}");
        }
    }
    if !report.plugin_adapters.is_empty() {
        println!();
        println!("Plugin adapters:");
        for a in &report.plugin_adapters {
            let (mark, state) = match &a.install_command {
                _ if a.installed => ("[OK]", "installed".to_string()),
                Some(command) => (
                    "[-- ]",
                    format!("installed at the first session start; now: {command}"),
                ),
                None => ("[!! ]", "not installed".to_string()),
            };
            println!("{mark} {}  {}  ({state})", a.plugin_id, a.binary);
        }
    }
    if report.event_store.large {
        println!();
        println!(
            "[-- ] Structured view history is {}. To delete old history, run `aoe acp prune --before <YYYY-MM-DD>`.",
            format_bytes(report.event_store.bytes)
        );
    }
    println!();
    println!("Overall: {}", overall);

    exit_unless_ok(overall);
    Ok(())
}

fn exit_unless_ok(overall: &str) {
    if overall != "ok" {
        std::process::exit(if overall == "partial" { 2 } else { 1 });
    }
}

fn agent_mark(entry: &AgentDoctorEntry) -> &'static str {
    if !entry.command_present || entry.version_issue.is_some() || !entry.problems.is_empty() {
        "[!! ]"
    } else if entry.maybe_too_old {
        "[-- ]"
    } else {
        "[OK]"
    }
}

fn overall_status(node_ok: bool, any_agent_ok: bool, any_version_issue: bool) -> &'static str {
    if node_ok && any_agent_ok && !any_version_issue {
        "ok"
    } else if node_ok || any_agent_ok {
        "partial"
    } else {
        "fail"
    }
}

fn check_node() -> NodeStatus {
    let path = match find_in_path("node") {
        Some(p) => p,
        None => {
            return NodeStatus {
                found: false,
                path: None,
                version: None,
                meets_minimum: None,
            };
        }
    };
    let output = std::process::Command::new(&path).arg("--version").output();
    let (version, meets_minimum) = match output {
        Ok(out) if out.status.success() => {
            let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let meets = node::meets_minimum(&raw);
            (Some(raw), meets)
        }
        _ => (None, None),
    };
    NodeStatus {
        found: true,
        path: Some(path),
        version,
        meets_minimum,
    }
}

fn agents() -> Result<()> {
    let registry = AgentRegistry::with_defaults();
    println!("Configured agents:");
    println!();
    for (name, spec) in registry.list() {
        let present = command_present(spec);
        let mark = if present { "[OK]" } else { "[!! ]" };
        println!("{} {:<14}  {}", mark, name, spec.description);
        if let Some(notice) = registry_lifecycle(name).notice() {
            println!("{}", crate::cli::lifecycle_notice_line("        ", &notice));
        }
        let args = if spec.args.is_empty() {
            String::new()
        } else {
            format!(" {}", spec.args.join(" "))
        };
        println!("        spawn: {}{}", spec.command, args);
    }
    Ok(())
}

fn lint_stream(path: &str, json: bool, require_hello: bool) -> Result<()> {
    use crate::acp::aoe_meta::lint::{lint, LintOptions};
    let opts = LintOptions { require_hello };
    let findings = if path == "-" {
        lint(std::io::stdin().lock(), opts)
    } else {
        let file = std::fs::File::open(path).with_context(|| format!("open {path}"))?;
        lint(std::io::BufReader::new(file), opts)
    };
    if json {
        crate::cli::output::print_json(&findings)?;
    } else {
        for f in &findings {
            println!("line {}: {}: {}", f.line, f.code, f.message);
        }
    }
    if !findings.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

pub(crate) fn ps_trap() -> Result<()> {
    anyhow::bail!(
        "`aoe acp ps` has been removed. Use the unified runtime view:\n  \
         aoe ps --acp                  live workers, with BUILD/MODEL/CWD/SOCKET\n  \
         aoe ps --acp --dead           every registry entry, as `acp ps` listed them\n  \
         aoe ps --acp --dead --json    same, machine-readable\n\
        \n\
        The JSON is a superset of the old schema (adds `substrate`, `state`, \
        `age_secs`, `model`), but rows now sort by substrate, then title, then \
        id rather than by `started_at`. Pipe through `jq 'sort_by(.started_at)'` \
        to restore the old order."
    )
}

enum WorkerShutdown {
    Stop { timeout_secs: u64 },
    Kill,
}

async fn shut_down_worker(id: &str, shutdown: WorkerShutdown) -> Result<()> {
    let (action, body) = match shutdown {
        WorkerShutdown::Stop { timeout_secs } => ("stop", StopAcpWorkerBody::stop(timeout_secs)),
        WorkerShutdown::Kill => ("kill", StopAcpWorkerBody::kill()),
    };
    crate::process::worker::validate_id(id)?;
    if let Some(raw) = std::env::var_os("AOE_DAEMON_URL") {
        let url = raw.to_str().context("AOE_DAEMON_URL must be valid UTF-8")?;
        anyhow::ensure!(!url.trim().is_empty(), "AOE_DAEMON_URL must not be empty");
    }
    let client = HttpClient::new(require_daemon().await?)?;
    match (shutdown, client.stop_acp_worker(id, body).await) {
        (WorkerShutdown::Stop { .. }, Ok(Some(pid))) => {
            println!("Stopped agent worker for {id} (PID {pid}).")
        }
        (WorkerShutdown::Stop { .. }, Ok(None)) => println!("No matching agent workers."),
        (WorkerShutdown::Kill, Ok(Some(pid))) => {
            println!("Killed agent worker for {id} (PID {pid}).")
        }
        (WorkerShutdown::Kill, Ok(None)) => {
            anyhow::bail!("No agent worker registry entry for session {id} on the selected Daemon");
        }
        (_, Err(err @ HttpError::AcpWorkerRetirementPending)) => {
            return Err(err).with_context(|| {
                format!("ACP {action} committed for {id}; Worker retirement is pending. Check the worker on the selected Daemon before retrying")
            });
        }
        (_, Err(err @ (HttpError::AcpWorkerStopUnsupported | HttpError::AcpWorkerKillUnsupported | HttpError::ReadOnly | HttpError::Unauthorized))) => return Err(err.into()),
        (_, Err(err @ HttpError::Server { status, .. })) if status.is_client_error() => return Err(err.into()),
        (_, Err(err)) => return Err(err).with_context(|| {
            format!("ACP {action} outcome unknown for {id}; check the worker on the selected Daemon before retrying")
        }),
    }
    Ok(())
}

async fn stop_all_from_cli(timeout_secs: u64) -> Result<()> {
    let targets = crate::process::worker_registry::list().unwrap_or_default();
    if targets.is_empty() {
        println!("No matching agent workers.");
        return Ok(());
    }
    stop_worker_records(&targets, timeout_secs).await?;
    Ok(())
}

pub(crate) async fn stop_all_workers(timeout_secs: u64) -> Result<usize> {
    use crate::process::worker_registry;
    let targets = worker_registry::list()?;
    stop_worker_records(&targets, timeout_secs).await?;
    Ok(targets.len())
}

/// The stop intent goes first so the supervisor reads a user stop, not a crash to respawn.
async fn settle_worker(
    record: &crate::process::worker_registry::WorkerRecord,
    timeout_secs: u64,
) -> Result<()> {
    crate::process::worker_registry::request_stop(record)?;
    signal_and_wait(record, timeout_secs).await
}

async fn stop_worker_record(
    record: &crate::process::worker_registry::WorkerRecord,
    timeout_secs: u64,
) -> Result<()> {
    settle_worker(record, timeout_secs).await?;
    crate::process::worker_registry::retire_selected(record)
}

async fn stop_worker_records(
    targets: &[crate::process::worker_registry::WorkerRecord],
    timeout_secs: u64,
) -> Result<()> {
    let mut failures = Vec::new();
    for record in targets {
        match stop_worker_record(record, timeout_secs).await {
            Ok(()) => println!(
                "Stopped agent worker for {} (PID {}).",
                record.session_id, record.pid
            ),
            Err(error) => failures.push(format!("{}: {error:#}", record.session_id)),
        }
    }
    anyhow::ensure!(
        failures.is_empty(),
        "Worker shutdown failures:\n{}",
        failures.join("\n")
    );
    Ok(())
}

fn recover(session: &str, confirm_prime_stopped: bool, confirm_worker_stopped: bool) -> Result<()> {
    if confirm_worker_stopped {
        crate::process::worker_registry::recover_worker(session)?;
        println!("Retired unprovable worker ownership for {session} on external shutdown confirmation; AoE did not verify all detached processes.");
        return Ok(());
    }
    anyhow::ensure!(
        confirm_prime_stopped,
        "external Prime shutdown must be confirmed"
    );
    let record = crate::process::worker_registry::load(session)?
        .ok_or_else(|| anyhow::anyhow!("No agent worker registry entry for session {session}"))?;
    crate::process::worker_registry::recover_untracked_prime(&record)?;
    println!(
        "Retired untracked Prime record for {} (PID {}, generation {}) on operator confirmation; AoE did not verify native shutdown.",
        record.session_id, record.pid, record.generation
    );
    Ok(())
}

async fn signal_and_wait(
    record: &crate::process::worker_registry::WorkerRecord,
    timeout_secs: u64,
) -> Result<()> {
    use crate::process::worker_registry;
    worker_registry::settle_runner(record, std::time::Duration::from_secs(timeout_secs)).await?;
    let record = record.clone();
    tokio::task::spawn_blocking(move || worker_registry::cleanup_runtime(&record)).await??;
    Ok(())
}

fn logs(session: Option<String>, follow: bool) -> Result<()> {
    use crate::process::worker_registry;
    let id = match session {
        Some(s) => s,
        None => {
            let records = worker_registry::list().unwrap_or_default();
            if records.len() == 1 {
                records[0].session_id.clone()
            } else if records.is_empty() {
                println!("No agent workers running. Use `aoe ps --acp --dead` to inspect.");
                return Ok(());
            } else {
                println!("Multiple agent workers running; pass --session <id>:");
                for r in records {
                    println!("  {}", r.session_id);
                }
                return Ok(());
            }
        }
    };
    let log_path = worker_registry::log_path_for(&id)?;
    if !log_path.exists() {
        println!(
            "No log file at {} (worker may not have started yet).",
            log_path.display()
        );
        return Ok(());
    }
    if follow {
        use std::io::{BufRead, BufReader, Seek, SeekFrom};
        let mut file = std::fs::File::open(&log_path)?;
        file.seek(SeekFrom::End(0))?;
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => std::thread::sleep(std::time::Duration::from_millis(200)),
                Ok(_) => print!("{line}"),
                Err(e) => {
                    eprintln!("read error: {e}");
                    break;
                }
            }
        }
    } else {
        let content = std::fs::read_to_string(&log_path)?;
        print!("{content}");
    }
    Ok(())
}

async fn restart(session: &str) -> Result<()> {
    if let Some(raw) = std::env::var_os("AOE_DAEMON_URL") {
        let url = raw.to_str().context("AOE_DAEMON_URL must be valid UTF-8")?;
        anyhow::ensure!(!url.trim().is_empty(), "AOE_DAEMON_URL must not be empty");
    }
    let client = HttpClient::new(require_daemon().await?)?;
    eprintln!("Restarting agent worker for {session}…");
    use crate::daemon::DaemonClientError;
    match client.restart_acp(session).await {
        Err(
            err @ HttpError::Daemon(
                DaemonClientError::InvalidMutationReceipt
                | DaemonClientError::Decode(_)
                | DaemonClientError::AuthenticatedDecode
                | DaemonClientError::ResponseTooLarge { .. },
            ),
        ) => {
            return Err(err).with_context(|| format!("could not confirm ACP restart for {session}"))
        }
        result => result?,
    }
    println!("Agent worker for {session} is running.");
    Ok(())
}

use crate::acp::client::{HttpClient, HttpError, WsMessage, REPLAY_PAGE_SIZE};
use crate::acp::protocol::{ApprovalDecisionWire, StopAcpWorkerBody};
use crate::cli::daemon_start::require_daemon;

async fn history(
    session: &str,
    since: u64,
    json: bool,
    last: Option<usize>,
    roles: &[super::acp_history::Role],
) -> Result<()> {
    let endpoint = require_daemon().await?;
    let client = HttpClient::new(endpoint)?;
    if json {
        let resp = client
            .replay_paged(session, since, REPLAY_PAGE_SIZE)
            .await
            .map_err(map_http)?;
        if resp.lost {
            eprintln!(
                "warning: retention window evicted events before seq {}; transcript is partial.",
                since
            );
        }
        for frame in &resp.frames {
            println!("{}", serde_json::to_string(&frame)?);
        }
        return Ok(());
    }
    let transcript = transcript_entries(&client, session, since, REPLAY_PAGE_SIZE).await?;
    if transcript.partial {
        eprintln!("warning: retention window evicted earlier events; transcript is partial.");
    }
    if transcript.entries.is_empty() {
        println!(
            "(no transcript entries after seq {since}; highest_seq={})",
            transcript.highest_seq
        );
        return Ok(());
    }
    use super::acp_history::{render, select};
    print!("{}", render(&select(transcript.entries, roles, last)));
    Ok(())
}

struct Transcript {
    entries: Vec<super::acp_history::Entry>,
    partial: bool,
    highest_seq: u64,
}

async fn transcript_entries(
    client: &HttpClient,
    session: &str,
    since: u64,
    page_size: u64,
) -> Result<Transcript> {
    let retained = client
        .replay_retained_snapshot_since(session, since, page_size)
        .await
        .map_err(map_http)?;
    Ok(Transcript {
        entries: super::acp_history::entries(&retained.transcript),
        partial: retained.incomplete,
        highest_seq: retained.highest_seq,
    })
}

async fn status(session: &str, json: bool) -> Result<()> {
    let endpoint = require_daemon().await?;
    let client = HttpClient::new(endpoint.clone())?;
    let probe = client.replay(session, u64::MAX).await.map_err(map_http)?;
    if json {
        let blob = serde_json::json!({
            "session_id": session,
            "highest_seq": probe.highest_seq,
            "lowest_seq": probe.lowest_seq,
            "daemon_source": format!("{:?}", endpoint.source),
        });
        println!("{}", serde_json::to_string_pretty(&blob)?);
        return Ok(());
    }
    println!("Agent session: {session}");
    println!("  daemon source: {:?}", endpoint.source);
    println!("  highest_seq  : {}", probe.highest_seq);
    println!(
        "  lowest_seq   : {}",
        probe
            .lowest_seq
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into())
    );
    if probe.highest_seq == 0 {
        println!("  state        : no events recorded yet (worker may be idle or not yet spawned)");
    }
    Ok(())
}

async fn prompt(session: &str, text: &str) -> Result<()> {
    let body = read_text_arg(text)?;
    let endpoint = require_daemon().await?;
    let client = HttpClient::new(endpoint)?;
    client
        .prompt(
            session,
            &body,
            None,
            false,
            crate::daemon::PromptOrigin::Cli,
        )
        .await
        .map_err(map_http)?;
    println!("prompt accepted ({} bytes)", body.len());
    Ok(())
}

async fn set_option(session: &str, config_id: &str, value: &str) -> Result<()> {
    let endpoint = require_daemon().await?;
    let client = HttpClient::new(endpoint)?;
    client
        .set_config_option(session, config_id, value)
        .await
        .map_err(map_http)?;
    println!("set {config_id}={value} requested");
    Ok(())
}

async fn approve(
    session: &str,
    nonce: &str,
    always: bool,
    deny: bool,
    option: Option<String>,
) -> Result<()> {
    let decision = match (always, deny) {
        (_, true) => ApprovalDecisionWire::Deny,
        (true, false) => ApprovalDecisionWire::AllowAlways,
        (false, false) => ApprovalDecisionWire::Allow,
    };
    let endpoint = require_daemon().await?;
    let client = HttpClient::new(endpoint)?;
    let label = match &option {
        Some(id) => format!("{decision:?} (option {id})"),
        None => format!("{decision:?}"),
    };
    client
        .resolve_approval(session, nonce, decision, option)
        .await
        .map_err(map_http)?;
    println!("approval {nonce} -> {label}");
    Ok(())
}

async fn cancel(session: &str, if_turn_seq: Option<u64>) -> Result<()> {
    let endpoint = require_daemon().await?;
    let client = HttpClient::new(endpoint)?;
    let disposition = client
        .cancel(session, if_turn_seq)
        .await
        .map_err(map_http)?;
    if disposition == "cancelling" {
        println!("cancel already in progress; nothing more was sent.");
        return Ok(());
    }
    println!(
        "{}",
        cancel_confirmation_message(crate::acp::acp_client::CANCEL_ESCALATION_GRACE.as_secs())
    );
    Ok(())
}

fn cancel_confirmation_message(escalation_grace_secs: u64) -> String {
    format!(
        "cancel sent. If a prompt is in flight and the agent does not stop within ~{escalation_grace_secs}s, \
the worker is restarted automatically and the transcript is preserved. If the session is idle, this is a no-op."
    )
}

async fn switch_agent(session: &str, target: &str, model: Option<&str>) -> Result<()> {
    let endpoint = require_daemon().await?;
    let client = HttpClient::new(endpoint)?;
    let resp = client
        .switch_agent(session, target, model, Some("manual"))
        .await
        .map_err(map_http)?;
    println!("switched agent for {session} -> {}", resp.agent);
    Ok(())
}

async fn switch_account(session: &str, tool: &str) -> Result<()> {
    let body = crate::daemon::RestartSessionBody {
        tool: Some(tool.to_owned()),
        require_account_carry: true,
        ..Default::default()
    };
    let row = super::session::restart_through_daemon(None, session, body, |row| {
        anyhow::ensure!(
            row.view == crate::session::View::Structured,
            "'{}' is not a structured session; use `aoe session restart --tool {tool}`",
            row.title
        );
        Ok(())
    })
    .await?;
    let (_, _, now) = super::session::daemon_row(None, |rows| {
        rows.iter()
            .find(|candidate| candidate.id == row.id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("session '{}' is gone", row.title))
    })
    .await?;
    let account = now.agent_name.as_deref().unwrap_or(&now.tool);
    if (&now.tool, &now.agent_name) == (&row.tool, &row.agent_name) {
        println!("account for {} stays {account}", row.title);
    } else {
        println!("switched account for {} -> {account}", row.title);
    }
    Ok(())
}

async fn switch_provider(session: &str, provider: &str, no_follow: bool, json: bool) -> Result<()> {
    let endpoint = require_daemon().await?;
    let client = HttpClient::new(endpoint.clone())?;
    submit_provider_switch(&endpoint, &client, session, provider, no_follow, json).await
}

async fn submit_provider_switch(
    endpoint: &crate::daemon::DaemonEndpoint,
    client: &HttpClient,
    session: &str,
    provider: &str,
    no_follow: bool,
    json: bool,
) -> Result<()> {
    let switch_id = uuid::Uuid::new_v4().to_string();
    provider_switch_resume(session, &switch_id);
    let response = client
        .switch_provider_with_id(session, provider, Some(&switch_id))
        .await;
    let resp = match response {
        Ok(response) => response,
        Err(error) if switch_submission_uncertain(&error) => {
            eprintln!(
                "switch submission response was lost; reading the same operation, not resubmitting"
            );
            let outcome = client.provider_switch_outcome(session, &switch_id).await
                .map_err(|repair| anyhow::anyhow!("switch outcome is unknown ({error}); status repair failed: {repair}. Do not submit a replacement switch; use the printed inspection command."))?;
            if no_follow && !outcome.committed && !outcome.state.is_terminal() {
                print_provider_switch_outcome(&outcome, json)?;
                anyhow::bail!("provider startup is not confirmed; inspect this operation without resubmitting");
            }
            return observe_provider_switch(endpoint, client, outcome, !no_follow, json).await;
        }
        Err(error) => {
            // A refusal answers as a failed start; the receipt says which it was.
            let refused = client
                .provider_switch_outcome(session, &switch_id)
                .await
                .ok()
                .filter(|outcome| {
                    outcome.state
                        == crate::acp::provider_switch::ProviderSwitchOutcomeState::Refused
                });
            let error = map_http(error);
            let Some(outcome) = refused else {
                return Err(error);
            };
            eprintln!("{error:#}");
            print_provider_switch_outcome(&outcome, json)?;
            return provider_switch_exit(&outcome);
        }
    };
    eprintln!(
        "provider startup for {session} -> {}: {}",
        resp.provider, resp.status
    );
    if resp.model_cleared {
        eprintln!("model pick replaced by the provider's default; model ids are provider-specific");
    }
    let Some(outcome) = resp.outcome else {
        if resp.context_reset {
            eprintln!(
                "warning: the conversation did not carry over; the agent starts a new one on {}",
                resp.provider
            );
        }
        if no_follow {
            eprintln!("this Daemon reports startup only; conversation access is unconfirmed");
            return Ok(());
        }
        anyhow::bail!("this Daemon does not provide durable provider-switch outcomes; startup succeeded but conversation access is unconfirmed. Upgrade the Daemon; the switch was not resubmitted.");
    };
    if no_follow {
        print_provider_switch_outcome(&outcome, json)?;
        if outcome.state.is_terminal() {
            return provider_switch_exit(&outcome);
        }
        if outcome.committed {
            eprintln!("startup accepted; detached without waiting for conversation confirmation");
            return Ok(());
        }
        anyhow::bail!(
            "provider startup is not confirmed; inspect this operation without resubmitting"
        );
    }
    observe_provider_switch(endpoint, client, outcome, true, json).await
}

fn switch_submission_uncertain(error: &HttpError) -> bool {
    use crate::daemon::DaemonClientError as Error;
    matches!(
        error,
        HttpError::Transport
            | HttpError::Daemon(
                Error::Transport
                    | Error::UnixTransport
                    | Error::Timeout
                    | Error::Decode(_)
                    | Error::AuthenticatedDecode
                    | Error::ResponseTooLarge { .. }
            )
    )
}

fn provider_switch_resume(session: &str, switch_id: &str) {
    eprintln!("provider switch {switch_id}; inspect/resume: aoe acp provider-switch-outcome {session} {switch_id} --follow");
}

fn print_provider_switch_outcome(
    outcome: &crate::acp::provider_switch::ProviderSwitchOutcome,
    json: bool,
) -> Result<()> {
    use crate::acp::provider_switch::ProviderSwitchOutcomeState::*;
    if json {
        println!("{}", serde_json::to_string(outcome)?);
        if outcome.state == Reset {
            eprintln!("warning: the conversation did not carry over; the agent starts a new one");
        }
        if outcome.state == Refused {
            eprintln!("warning: the new provider refused this conversation");
        }
    } else {
        let description = match outcome.state {
            Switching => "starting provider; conversation access is unconfirmed",
            Pending => "waiting for a real message to confirm conversation access",
            Validated => "conversation access confirmed through the first successful message (not a guarantee of semantic recall)",
            Reset => "warning: the conversation did not carry over; the agent starts a new one",
            Refused => "warning: the new provider refused this conversation",
            Interrupted => "observation interrupted; conversation access is unconfirmed",
            Failed => "switch failed; conversation access is unconfirmed (inspect the Session's current provider)",
            Superseded => "replaced by another switch; conversation access is unconfirmed",
        };
        eprintln!("{}: {description}", outcome.switch_id);
        if let Some(successor) = &outcome.successor_switch_id {
            eprintln!("successor operation: {successor}");
        }
    }
    if outcome.state == Refused {
        if outcome.committed {
            eprintln!(
                "to recover, switch back with `aoe acp switch-provider {} <previous-provider>`, or recover in the web dashboard",
                outcome.session_id
            );
        } else {
            eprintln!("the session stays on its previous provider");
        }
    }
    Ok(())
}

fn provider_switch_exit(
    outcome: &crate::acp::provider_switch::ProviderSwitchOutcome,
) -> Result<()> {
    use crate::acp::provider_switch::ProviderSwitchOutcomeState::*;
    match outcome.state {
        Validated | Switching | Pending => Ok(()),
        Reset | Refused | Interrupted | Failed | Superseded => Err(super::Exit(1).into()),
    }
}

async fn observe_provider_switch(
    endpoint: &crate::daemon::DaemonEndpoint,
    client: &HttpClient,
    initial: crate::acp::provider_switch::ProviderSwitchOutcome,
    follow: bool,
    json: bool,
) -> Result<()> {
    provider_switch_resume(&initial.session_id, &initial.switch_id);
    print_provider_switch_outcome(&initial, json)?;
    if !follow || initial.state.is_terminal() {
        return provider_switch_exit(&initial);
    }
    follow_provider_switch_until(endpoint, client, initial, json, tokio::signal::ctrl_c()).await
}

async fn follow_provider_switch_until(
    endpoint: &crate::daemon::DaemonEndpoint,
    client: &HttpClient,
    initial: crate::acp::provider_switch::ProviderSwitchOutcome,
    json: bool,
    detach: impl Future<Output = std::io::Result<()>>,
) -> Result<()> {
    tokio::select! {
        result = follow_provider_switch(endpoint, client, initial, json) => result,
        signal = detach => {
            signal?;
            eprintln!("detached only; the provider switch and any real message continue on the Daemon");
            Err(super::Exit(130).into())
        }
    }
}

async fn follow_provider_switch(
    endpoint: &crate::daemon::DaemonEndpoint,
    client: &HttpClient,
    mut current: crate::acp::provider_switch::ProviderSwitchOutcome,
    json: bool,
) -> Result<()> {
    loop {
        let mut fatal_transport = None;
        match crate::acp::client::ws::connect_provider_switch(
            endpoint,
            &current.session_id,
            &current.switch_id,
        )
        .await
        {
            Ok(mut socket) => {
                while let Some(message) = socket.recv().await {
                    match message {
                        Ok(WsMessage::ProviderSwitchOutcome(outcome)) => {
                            if outcome.switch_id != current.switch_id
                                || outcome.session_id != current.session_id
                                || outcome.revision <= current.revision
                            {
                                continue;
                            }
                            print_provider_switch_outcome(&outcome, json)?;
                            current = outcome;
                            if current.state.is_terminal() {
                                return provider_switch_exit(&current);
                            }
                        }
                        Ok(WsMessage::ProviderSwitchUnavailable { reason, .. }) => {
                            fatal_transport = Some(format!("outcome unavailable: {reason}"));
                            break;
                        }
                        Err(error) => {
                            if !provider_switch_socket_retryable(&error) {
                                fatal_transport = Some(error.to_string());
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
            Err(error) => {
                if !provider_switch_socket_retryable(&error) {
                    fatal_transport = Some(error.to_string());
                }
            }
        }
        // A terminal commit may have landed just before disconnect. Repair from the ledger,
        // never replay the POST and never infer continuity from a transcript terminal.
        let repaired = client.provider_switch_outcome(&current.session_id, &current.switch_id).await
            .map_err(|error| anyhow::anyhow!("provider-switch observation disconnected; last durable revision {} is unconfirmed. Status repair failed: {error}. Resume with the printed inspection command.", current.revision))?;
        if repaired.revision > current.revision {
            print_provider_switch_outcome(&repaired, json)?;
            current = repaired;
        }
        if current.state.is_terminal() {
            return provider_switch_exit(&current);
        }
        if let Some(error) = fatal_transport {
            anyhow::bail!("provider-switch observation cannot continue ({error}); last durable revision {} remains unconfirmed. Resume with the printed inspection command.", current.revision);
        }
        // Transport retry cadence, not a validation deadline. Only a genuine prompt decides.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

fn provider_switch_socket_retryable(error: &crate::daemon::WsError) -> bool {
    matches!(
        error,
        crate::daemon::WsError::Transport | crate::daemon::WsError::UnexpectedClose(_)
    )
}

async fn attach(session: &str) -> Result<()> {
    crate::tui::structured_view::run_standalone(session).await
}

async fn tail(session: &str, since: u64) -> Result<()> {
    let endpoint = require_daemon().await?;
    let mut handle = crate::acp::client::ws_connect(&endpoint, session, since).await?;
    while let Some(msg) = handle.recv().await {
        match msg {
            Ok(WsMessage::Frame(frame)) => {
                let line = serde_json::to_string(&*frame)?;
                println!("{line}");
            }
            Ok(WsMessage::Lagged) => {
                eprintln!("warning: ring buffer lagged; some events lost. Refetch with `aoe acp history <session>`.");
            }
            Ok(WsMessage::CursorOutsideRetainedHistory) => {
                eprintln!("warning: cursor outside retained history; some events lost.");
            }
            Ok(WsMessage::TranscriptSnapshot { .. })
            | Ok(WsMessage::TranscriptDelta { .. })
            | Ok(WsMessage::ReducedState { .. })
            | Ok(WsMessage::ProviderSwitchOutcome(_))
            | Ok(WsMessage::ProviderSwitchUnavailable { .. }) => {}
            Err(e) => {
                eprintln!("ws error: {e}");
                anyhow::bail!("ws disconnected: {e}");
            }
        }
    }
    Ok(())
}

fn read_text_arg(text: &str) -> Result<String> {
    if text == "-" {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        Ok(buf.trim_end_matches('\n').to_string())
    } else {
        Ok(text.to_string())
    }
}

fn map_http(e: HttpError) -> anyhow::Error {
    anyhow::Error::new(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn switch_outcome_fixture(
        state: crate::acp::provider_switch::ProviderSwitchOutcomeState,
        revision: u64,
    ) -> crate::acp::provider_switch::ProviderSwitchOutcome {
        use crate::acp::provider_switch::{ProviderSwitchOutcome, ProviderSwitchOutcomeState::*};
        ProviderSwitchOutcome {
            version: 1,
            switch_id: "operation".into(),
            session_id: "s".into(),
            provider: "vertex".into(),
            revision,
            state,
            committed: true,
            context_reset: match state {
                Validated => Some(false),
                Reset => Some(true),
                _ => None,
            },
            reason: None,
            validation: None,
            successor_switch_id: None,
        }
    }

    #[tokio::test]
    async fn a_lost_provider_switch_response_repairs_its_preminted_id() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState::Validated;
        use axum::{
            extract::Path,
            routing::{get, post},
            Router,
        };
        let (submitted, received) = tokio::sync::mpsc::unbounded_channel::<String>();
        let received = std::sync::Arc::new(tokio::sync::Mutex::new(received));
        let app = Router::new()
            .route(
                "/api/sessions/s/acp/switch-provider",
                post(
                    move |axum::Json(body): axum::Json<
                        crate::acp::protocol::SwitchProviderRequest,
                    >| {
                        let submitted = submitted.clone();
                        async move {
                            let id = body.switch_id.expect("pre-minted before POST");
                            assert!(uuid::Uuid::parse_str(&id).is_ok());
                            submitted.send(id).unwrap();
                            // A partial/invalid successful reply is not a switch refusal.
                            "{"
                        }
                    },
                ),
            )
            .route(
                "/api/sessions/s/acp/provider-switches/{id}",
                get(move |Path(id): Path<String>| {
                    let received = received.clone();
                    async move {
                        let mut received = received.lock().await;
                        assert_eq!(received.try_recv().unwrap(), id);
                        assert!(matches!(
                            received.try_recv(),
                            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                        ));
                        let mut outcome = switch_outcome_fixture(Validated, 2);
                        outcome.switch_id = id;
                        axum::Json(outcome)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = crate::daemon::DaemonEndpoint::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
            crate::daemon::Source::Env,
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(endpoint.clone()).unwrap();
        submit_provider_switch(&endpoint, &client, "s", "vertex", false, true)
            .await
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn provider_switch_detach_closes_only_the_observer() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState::Pending;
        use axum::{
            extract::ws::{Message, WebSocketUpgrade},
            routing::get,
            Router,
        };
        let attached = std::sync::Arc::new(tokio::sync::Notify::new());
        let closed = std::sync::Arc::new(tokio::sync::Notify::new());
        let app = Router::new().route("/sessions/s/acp/ws", get({
            let attached = attached.clone(); let closed = closed.clone();
            move |ws: WebSocketUpgrade| {
                let attached = attached.clone(); let closed = closed.clone();
                async move { ws.on_upgrade(move |mut socket| async move {
                    socket.send(Message::Text(serde_json::json!({"kind":"protocol", "version":crate::daemon::RUNTIME_PROTOCOL_VERSION}).to_string().into())).await.unwrap();
                    socket.send(Message::Ping(Vec::new().into())).await.unwrap();
                    assert!(matches!(socket.recv().await, Some(Ok(Message::Pong(_)))));
                    attached.notify_one();
                    assert!(matches!(socket.recv().await, Some(Ok(Message::Close(_))) | None));
                    closed.notify_one();
                }) }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = crate::daemon::DaemonEndpoint::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
            crate::daemon::Source::Env,
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(endpoint.clone()).unwrap();
        let interrupted = follow_provider_switch_until(
            &endpoint,
            &client,
            switch_outcome_fixture(Pending, 1),
            false,
            async {
                attached.notified().await;
                Ok(())
            },
        );
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), interrupted)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.downcast_ref::<super::super::Exit>().unwrap().0, 130);
        tokio::time::timeout(std::time::Duration::from_secs(2), closed.notified())
            .await
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn provider_switch_follow_repairs_disconnect_without_another_post() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState::*;
        use axum::{
            extract::ws::{Message, WebSocketUpgrade},
            routing::{get, post},
            Router,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for terminal in [Validated, Reset, Refused, Interrupted, Failed, Superseded] {
            let reads = Arc::new(AtomicUsize::new(0));
            let posts = Arc::new(AtomicUsize::new(0));
            let outcome = switch_outcome_fixture(terminal, 2);
            let app = Router::new()
                .route("/sessions/s/acp/ws", get(|ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(|mut socket| async move {
                        socket.send(Message::Text(serde_json::json!({"kind":"protocol", "version":crate::daemon::RUNTIME_PROTOCOL_VERSION}).to_string().into())).await.unwrap();
                        socket.send(Message::Close(None)).await.unwrap();
                    })
                }))
                .route("/api/sessions/s/acp/provider-switches/operation", get({
                    let reads = reads.clone();
                    move || { let reads = reads.clone(); let outcome = outcome.clone(); async move {
                        reads.fetch_add(1, Ordering::SeqCst);
                        axum::Json(outcome)
                    }}
                }))
                .route("/api/sessions/s/acp/switch-provider", post({
                    let posts = posts.clone();
                    move || { let posts = posts.clone(); async move {
                        posts.fetch_add(1, Ordering::SeqCst);
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR
                    }}
                }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = crate::daemon::DaemonEndpoint::new(
                format!("http://{}", listener.local_addr().unwrap()),
                None,
                crate::daemon::Source::Env,
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = HttpClient::new(endpoint.clone()).unwrap();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                follow_provider_switch(
                    &endpoint,
                    &client,
                    switch_outcome_fixture(Pending, 1),
                    true,
                ),
            )
            .await
            .unwrap();
            if terminal == Validated {
                assert!(result.is_ok());
            } else {
                assert_eq!(
                    result
                        .unwrap_err()
                        .downcast_ref::<super::super::Exit>()
                        .unwrap()
                        .0,
                    1
                );
            }
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            assert_eq!(posts.load(Ordering::SeqCst), 0);
            server.abort();
        }
    }

    #[tokio::test]
    async fn provider_switch_protocol_failure_repairs_once_then_exits_unconfirmed() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState::Pending;
        use axum::{
            extract::ws::{Message, WebSocketUpgrade},
            routing::get,
            Router,
        };
        let app = Router::new()
            .route("/sessions/s/acp/ws", get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    socket.send(Message::Text(serde_json::json!({"kind":"protocol", "version":crate::daemon::RUNTIME_PROTOCOL_VERSION + 1}).to_string().into())).await.unwrap();
                })
            }))
            .route("/api/sessions/s/acp/provider-switches/operation", get(|| async { axum::Json(switch_outcome_fixture(Pending, 1)) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = crate::daemon::DaemonEndpoint::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
            crate::daemon::Source::Env,
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(endpoint.clone()).unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            follow_provider_switch(
                &endpoint,
                &client,
                switch_outcome_fixture(Pending, 1),
                false,
            ),
        )
        .await
        .unwrap();
        assert!(result.unwrap_err().to_string().contains("unconfirmed"));
        server.abort();
    }

    #[test]
    fn prune_date_is_local_midnight_and_never_in_the_future() {
        let zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(2));
        let at = |y, m, d, minute| {
            let time = jiff::civil::date(y, m, d).at(0, minute, 0, 0);
            time.to_zoned_datetime(zone.clone()).unwrap()
        };
        let midnight = |y, m, d| at(y, m, d, 0);
        // Still the 29th in UTC.
        let now = at(2026, 12, 30, 30);
        for (date, expected) in [
            ("2026-01-02", Ok(midnight(2026, 1, 2))),
            ("2026-12-30", Ok(midnight(2026, 12, 30))),
            ("2026-12-31", Err("future")),
            ("2026-13-01", Err("YYYY-MM-DD")),
            ("last week", Err("YYYY-MM-DD")),
        ] {
            let got = prune_before_ms(date, &now).map_err(|error| error.to_string());
            match expected {
                Ok(at) => assert_eq!(got, Ok(at.timestamp().as_millisecond()), "{date}"),
                Err(says) => {
                    let error = got.expect_err(date);
                    assert!(error.contains(says), "{date}: {error}");
                }
            }
        }
    }

    #[test]
    fn a_prune_offers_to_shrink_only_when_worth_it_and_fails_unless_it_shrank() {
        let plan = |events, unused_bytes| PruneHistoryPlan {
            events,
            sessions: events,
            store_bytes: 100 * WORTH_SHRINKING,
            unused_bytes,
        };
        for (plan, question) in [
            (plan(1, 0), Some("Delete this history?")),
            (plan(0, WORTH_SHRINKING), Some("Shrink the file?")),
            (plan(0, WORTH_SHRINKING - 1), None),
        ] {
            let asked = prune_question(&plan, "2026-01-31").map(|(_, question)| question);
            assert_eq!(asked, question);
        }
        for (result, ok) in [
            (PruneHistoryResult::Shrunk, true),
            (PruneHistoryResult::NotShrunk, false),
            (PruneHistoryResult::DeleteFailed, false),
        ] {
            let outcome = PruneHistoryOutcome {
                events: 1,
                sessions: 1,
                bytes_before: 2,
                bytes_after: 1,
                result,
            };
            assert_eq!(report_prune(&outcome).is_ok(), ok, "{result:?}");
        }
    }

    /// A pruned log (first retained seq 5) served in two pages of two frames.
    #[tokio::test]
    async fn transcript_reads_past_a_retention_gap_to_the_newest_entries() {
        use axum::{extract::Query, routing::get, Router};
        use std::collections::HashMap;
        let frame = move |seq: u64| {
            serde_json::json!({
                "session_id": "s", "seq": seq,
                "scope": "history_only",
                "event": {"AgentMessageChunk": {"text": format!("m{seq}"), "message_id": format!("id{seq}")}},
            })
        };
        let app = Router::new().route(
            "/api/sessions/{id}/acp/replay",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                let first = q["since"] == "0";
                axum::Json(serde_json::json!({
                    "frames": if first { vec![frame(5), frame(6)] } else { vec![frame(7), frame(8)] },
                    "lost": first, "highest_seq": 8, "lowest_seq": 5,
                    "next_cursor": if first { 6 } else { 8 }, "has_more": first,
                    "history_identity": "snapshot",
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = HttpClient::new(crate::daemon::DaemonEndpoint::new(
            base,
            Some("token".into()),
            crate::daemon::Source::Env,
        ))
        .unwrap();
        let got = transcript_entries(&client, "s", 0, 2).await.unwrap();
        server.abort();
        let texts: Vec<_> = got.entries.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["m5", "m6", "m7", "m8"]);
        assert!(got.partial);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn bulk_stop_settles_later_workers_after_native_failure() {
        use crate::process::worker_registry::{self, WorkerRecord};
        let _app = crate::session::test_support::isolate_app_dir();
        let make = |id: &str, key: &str| {
            WorkerRecord::new(
                id.into(),
                i32::MAX as u32,
                worker_registry::socket_path_for(id).unwrap(),
                key.into(),
                key.into(),
                "/tmp".into(),
                None,
                vec![],
                vec![],
                None,
                None,
            )
        };
        let failed = make("untracked-prime", "prime-agent");
        let healthy = make("healthy-worker", "aoe-agent");
        for record in [&failed, &healthy] {
            worker_registry::save(record).unwrap();
        }
        let error = stop_worker_records(&[failed.clone(), healthy], 0)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("untracked-prime"));
        assert_eq!(
            worker_registry::load(&failed.session_id)
                .unwrap()
                .unwrap()
                .pid,
            failed.pid
        );
        assert!(worker_registry::load("healthy-worker").unwrap().is_none());
    }

    fn own_adapter_row(base: &ResolvedAcpAgent, command: &str, pin: &str) -> ResolvedAcpAgent {
        let mut row = base.clone();
        row.id = "acme".into();
        row.spec.command = command.into();
        row.adapter = Some(aoe_plugin_api::agent_integration::AcpAdapter {
            upstream_package: "@acme/acme-acp".into(),
            upstream_pin: pin.into(),
            package_dir: "adapter".into(),
            binary: None,
            agent_cli: None,
        });
        row.spec.plugin_adapter = Some(crate::acp::adapters::PluginAdapter {
            plugin_id: "acme".into(),
            plugin_dir: "/nonexistent".into(),
            agent_id: "acme".into(),
            binary: command.into(),
            args: Vec::new(),
            upstream_package: "@acme/acme-acp".into(),
            upstream_pin: pin.into(),
            package_dir: "adapter".into(),
            agent_cli: None,
            granted_digest: None,
        });
        row
    }

    fn proxied(mut row: ResolvedAcpAgent, compat: Option<Option<&str>>) -> ResolvedAcpAgent {
        use crate::acp::acp_client::{ProxyFailurePolicy, ProxySpec};
        row.proxy = Some(ProxySpec {
            plugin_id: "acme".into(),
            command: "/nonexistent/proxy".into(),
            args: Vec::new(),
            failure_policy: ProxyFailurePolicy::Refuse,
            display_name: "Acme".into(),
            compat: Default::default(),
            adapter: compat.map(|min| crate::acp::agent_compat::DeclaredCompat {
                min_version: min.map(|v| semver::Version::parse(v).unwrap()),
                ..Default::default()
            }),
            bundled: None,
        });
        row
    }

    #[test]
    #[serial_test::serial]
    fn doctor_version_verdict_judges_the_copy_a_session_runs() {
        use crate::acp::acp_client::ProxyFailurePolicy;
        use crate::acp::agent_compat::OPENCODE_MIN_VERSION;
        use crate::acp::version_probe::ProbeStatus;

        let reg =
            AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(vec![]));
        let base = reg.resolved("claude-code").unwrap();
        let opencode = reg.resolved("opencode").unwrap();
        let own = |command, pin, compat| proxied(own_adapter_row(base, command, pin), compat);
        let tool = |command: &str, compat| {
            let mut row = base.clone();
            row.spec.command = command.into();
            proxied(row, compat)
        };
        let ver = |v: &str| {
            let parsed = semver::Version::parse(v).unwrap();
            Some(ProbeStatus::Version { parsed })
        };
        let weird = Some(ProbeStatus::Unparseable { raw: "?".into() });
        let min = |v| Some(Some(v));
        let _unset = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR"]);
        let (pins, unknown_pins) = (core_pins(), CorePins::new());

        let cases = [
            (own("claude-agent-acp", "0.1.0", None), None, true),
            (own("acme-acp", "1.2.3", min("1.2.3")), None, false),
            (tool("claude-agent-acp", min("99.0.0")), None, true),
            (tool("wraptool", min("2.0.0")), ver("1.0.0"), true),
            (tool("opencode", min("1.0.0")), ver("1.2.0"), false),
            (tool("opencode", Some(None)), ver("1.0.0"), false),
            (opencode.clone(), ver("1.15.0"), true),
            (proxied(opencode.clone(), None), ver("1.15.0"), true),
            (opencode.clone(), ver(OPENCODE_MIN_VERSION), false),
            (opencode.clone(), weird.clone(), true),
        ];
        for (row, probe, has_issue) in cases {
            let VersionCheck { issue, notes, .. } =
                version_verdict(&row, true, &pins, false, probe.as_ref());
            let label = format!("{} {:?} {probe:?}", row.spec.command, row.proxy);
            assert_eq!(issue.is_some(), has_issue, "{label}: {issue:?}");
            assert!(notes.is_empty(), "{label}: {notes:?}");
        }
        let mut pinned = own("acme-acp", "1.2.3", min("2.0.0"));
        let proxy = pinned.proxy.as_mut().unwrap();
        proxy.failure_policy = ProxyFailurePolicy::NeutralBoot;
        proxy.bundled = Some(base.spec.clone());
        let issue = version_verdict(&pinned, true, &pins, false, ver("9.0.0").as_ref()).issue;
        let issue = issue.unwrap();
        for part in ["1.2.3", ">=2.0.0", "fall back to aoe's `claude-agent-acp`"] {
            assert!(issue.reason.contains(part), "{issue:?}");
        }
        assert!(issue.install_command.is_none());
        let refused = version_verdict(&pinned, false, &pins, false, None)
            .issue
            .unwrap();
        assert!(!refused.reason.contains("fall back"), "{refused:?}");
        pinned.proxy.as_mut().unwrap().failure_policy = ProxyFailurePolicy::Refuse;
        let refused = version_verdict(&pinned, true, &pins, false, None)
            .issue
            .unwrap();
        assert!(!refused.reason.contains("fall back"), "{refused:?}");
        let unknown = version_verdict(
            &tool("wraptool", min("2.0.0")),
            true,
            &pins,
            false,
            weird.as_ref(),
        );
        assert!(
            unknown.issue.is_none() && unknown.notes.len() == 1,
            "{unknown:?}"
        );
        let deferred = version_verdict(opencode, true, &pins, true, weird.as_ref());
        assert!(
            deferred.issue.is_none() && deferred.notes.len() == 1,
            "{deferred:?}"
        );
        let mut launcher = tool("npx", min("2.0.0"));
        launcher.spec.args = vec!["@acme/acme-acp".into()];
        let deferred = version_verdict(&launcher, true, &pins, false, ver("1.0.0").as_ref());
        assert!(
            deferred.issue.is_none() && deferred.notes.len() == 1,
            "{deferred:?}"
        );
        let mut takeover = tool("opencode", min("2.0.0"));
        takeover.spec.args = opencode.spec.args.clone();
        takeover.proxy.as_mut().unwrap().bundled = Some(opencode.spec.clone());
        let judged = version_verdict(&takeover, true, &pins, false, ver("1.0.0").as_ref());
        assert!(
            judged.issue.is_some() && judged.notes.is_empty(),
            "{judged:?}"
        );
        for row in [&tool("claude-agent-acp", min("99.0.0")), base] {
            let VersionCheck { issue, notes, .. } =
                version_verdict(row, true, &unknown_pins, false, None);
            assert!(issue.is_none() && notes.len() == 1, "{issue:?} {notes:?}");
        }
        assert!(version_verdict(base, false, &unknown_pins, false, None)
            .notes
            .is_empty());
    }

    #[test]
    fn config_may_change_copy_covers_every_source_a_session_reads() {
        let adds = |edit: fn(&mut crate::session::Config)| {
            let mut config = crate::session::Config::default();
            edit(&mut config);
            config_may_change_copy(&config)
        };
        assert!(!adds(|_| ()));
        assert!(adds(|c| c.environment = vec!["ACME_OPENCODE=1".into()]));
        assert!(adds(|c| c.session.inherit_host_environment = true));
        assert!(adds(|c| c.host_hooks.before_session = vec!["mint".into()]));
    }

    #[test]
    fn doctor_marks_a_possibly_outdated_agent_neither_ok_nor_failed() {
        let issue = AgentVersionIssue {
            reason: "installed 1.0.0".into(),
            install_command: None,
        };
        for (version_issue, maybe_too_old, mark) in [
            (None, false, "[OK]"),
            (None, true, "[-- ]"),
            (Some(issue), true, "[!! ]"),
        ] {
            let entry = AgentDoctorEntry {
                name: "opencode".into(),
                source: "builtin".into(),
                command_present: true,
                description: String::new(),
                lifecycle: crate::agents::AgentLifecycle::Active,
                version_issue,
                maybe_too_old,
                problems: vec![],
                notes: vec![],
                install_hint: None,
            };
            assert_eq!(agent_mark(&entry), mark);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn doctor_judges_a_path_tool_by_its_probe_unless_another_copy_may_run() {
        let _app = crate::session::test_support::isolate_app_dir();
        let unrestricted = AgentPolicy::for_test(false, &[]);
        let reg =
            AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(vec![]));
        let opencode = reg.resolved("opencode").unwrap();
        let declaring = |allowlist: &[&str], defaults: &[(&str, &str)]| {
            let mut row = opencode.clone();
            let allowlist: Vec<String> = allowlist.iter().map(|key| key.to_string()).collect();
            row.spec.env_allowlist = Some(allowlist.clone());
            row.spec.plugin_env = Some(aoe_plugin_api::agent_integration::AcpEnv {
                allowlist,
                defaults: defaults
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
                ..Default::default()
            });
            row
        };
        let forwards = declaring(&["ACME_OPENCODE"], &[]);

        let dir = tempfile::tempdir().unwrap();
        for (host, session, too_old) in [("1.15.0", "1.16.0", true), ("1.16.0", "1.15.0", false)] {
            let sets = declaring(&[], &[("ACME_OPENCODE", session)]);
            let wrapper = dir.path().join(host).join("opencode");
            std::fs::create_dir(wrapper.parent().unwrap()).unwrap();
            let script = format!("echo \"${{GEMINI_API_KEY:-${{ACME_OPENCODE:-{host}}}}}\"");
            crate::session::test_support::write_script(&wrapper, &script);
            let same = wrapper.to_str().unwrap();
            let with_args = format!("{same} --profile modern");
            for (row, exported, (tool, command), deferred) in [
                (opencode, "GEMINI_API_KEY", ("", ""), true),
                (&forwards, "ACME_OPENCODE", ("", ""), true),
                (&sets, "ACME_UNRELATED", ("", ""), true),
                (opencode, "ACME_OPENCODE", ("", ""), false),
                (&forwards, "GEMINI_API_KEY", ("", ""), false),
                (opencode, "ACME_UNRELATED", ("opencode", "/opt/oc"), true),
                (opencode, "ACME_UNRELATED", ("claude", "/opt/oc"), false),
                (opencode, "ACME_UNRELATED", ("opencode", &with_args), true),
                (opencode, "ACME_UNRELATED", ("opencode", same), false),
            ] {
                let builtin = crate::acp::install_hints::env_allowlist_for("opencode");
                let _env = crate::session::test_support::EnvGuard::unset(builtin)
                    .and_set(exported, session);
                let mut row = row.clone();
                row.spec.command = same.into();
                let mut config = crate::session::Config::default();
                config.session.agent_command_override = [(tool.into(), command.into())].into();
                let VersionCheck {
                    issue,
                    notes,
                    maybe_too_old,
                } = check_version(&reg, &config, &unrestricted, None, &row, true).await;
                assert_eq!(
                    (issue.is_some(), maybe_too_old),
                    (too_old && !deferred, too_old && deferred),
                    "{exported} {tool} {command}: {issue:?}"
                );
                let noted = notes.iter().any(|note| note.contains(host));
                assert_eq!(noted, deferred, "{exported} {tool} {command}: {notes:?}");
            }
            let external = wrapper.with_file_name("wraptool");
            std::fs::copy(&wrapper, &external).unwrap();
            let mut row = proxied(
                reg.resolved("claude-code").unwrap().clone(),
                Some(Some("1.16.0")),
            );
            row.spec.command = external.to_str().unwrap().into();
            row.spec.env_allowlist = None;
            let config = crate::session::Config::default();
            let VersionCheck { issue, .. } =
                check_version(&reg, &config, &unrestricted, None, &row, true).await;
            assert_eq!(issue.is_some(), too_old, "wraptool {host}: {issue:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn doctor_judges_a_path_tool_only_when_the_daemon_runs_the_same_copy() {
        let _app = crate::session::test_support::isolate_app_dir();
        let reg =
            AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(vec![]));
        let row = reg.resolved("opencode").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bins = ["old", "new"].map(|name| dir.path().join(name));
        for (bin, version) in bins.iter().zip(["1.15.0", "99.0.0"]) {
            std::fs::create_dir(bin).unwrap();
            let helper = bin.join("opencode-helper");
            crate::session::test_support::write_script(&helper, &format!("echo {version}"));
        }
        let wrapper = dir.path().join("opencode");
        crate::session::test_support::write_script(&wrapper, "exec opencode-helper");
        let paths = bins.map(|bin| std::env::join_paths([dir.path(), &bin]).unwrap());
        let allowlist = crate::acp::install_hints::env_allowlist_for("opencode");
        let as_daemon = |path: &std::ffi::OsStr, key: Option<&'static str>| {
            let env = crate::session::test_support::EnvGuard::unset(allowlist)
                .and_set("PATH", path.to_str().unwrap());
            let _env = match key {
                Some(key) => env.and_set(key, "key"),
                None => env,
            };
            let launch = PathLaunch::of(&row.spec).unwrap();
            AcpLaunches {
                path_tools: [(row.id.clone(), launch)].into(),
                ..Default::default()
            }
        };
        let same = as_daemon(&paths[0], None);
        let other = as_daemon(&paths[1], None);
        let exported = as_daemon(&paths[0], Some("GEMINI_API_KEY"));
        let data_home = as_daemon(&paths[0], Some("XDG_DATA_HOME"));
        let home = as_daemon(&paths[0], Some("HOME"));
        let silent = AcpLaunches::default();
        let relative = std::env::join_paths([dir.path(), "node_modules/.bin".as_ref()]).unwrap();
        let relative = &as_daemon(&relative, None).path_tools[&row.id];
        assert!(!relative.same_lookup(relative), "{relative:?}");
        let _env = crate::session::test_support::EnvGuard::unset(allowlist)
            .and_set("PATH", paths[0].to_str().unwrap());
        let config = crate::session::Config::default();
        let policy = AgentPolicy::for_test(false, &[]);
        for (label, daemon, definitive) in [
            ("no daemon", None, true),
            ("same copy", Some(&same), true),
            ("same wrapper, another helper", Some(&other), false),
            ("daemon's variable", Some(&exported), false),
            ("daemon's data folder", Some(&data_home), false),
            ("daemon's home", Some(&home), false),
            ("no answer", Some(&silent), false),
        ] {
            let VersionCheck {
                issue,
                maybe_too_old,
                ..
            } = check_version(&reg, &config, &policy, daemon, row, true).await;
            assert_eq!(
                (issue.is_some(), maybe_too_old),
                (definitive, !definitive),
                "{label}: {issue:?}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn doctor_judges_aoes_adapter_by_the_version_the_daemon_runs() {
        let _app = crate::session::test_support::isolate_app_dir();
        let reg =
            AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(vec![]));
        let base = reg.resolved("claude-code").unwrap().clone();
        let row = proxied(base, Some(Some("99.0.0")));
        let config = crate::session::Config::default();
        let policy = AgentPolicy::for_test(false, &[]);
        let as_process = |prebuilt: &str| {
            let _env =
                crate::session::test_support::EnvGuard::set(&[("AOE_ACP_ADAPTERS_DIR", prebuilt)]);
            AcpLaunches {
                core_pins: core_pins(),
                ..Default::default()
            }
        };
        let (installs, prebuilt) = (as_process(""), as_process("/opt/adapters"));
        for (doctor_dir, daemon, definitive) in [
            ("", None, true),
            ("", Some(&installs), true),
            ("", Some(&prebuilt), false),
            ("/opt/adapters", None, false),
            ("/opt/adapters", Some(&installs), true),
        ] {
            let _env = crate::session::test_support::EnvGuard::set(&[(
                "AOE_ACP_ADAPTERS_DIR",
                doctor_dir,
            )]);
            let VersionCheck { issue, notes, .. } =
                check_version(&reg, &config, &policy, daemon, &row, true).await;
            let label = format!("{doctor_dir:?} {daemon:?}: {issue:?} {notes:?}");
            assert_eq!(
                (issue.is_some(), notes.is_empty()),
                (definitive, definitive),
                "{label}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn doctor_defers_a_path_tool_only_when_every_launch_has_its_own_config_dir() {
        let _app = crate::session::test_support::isolate_app_dir();
        let unrestricted = AgentPolicy::for_test(false, &[]);
        let dir = tempfile::tempdir().unwrap();
        let command = dir.path().join("wraptool");
        crate::session::test_support::write_script(&command, "echo 1.0.0");
        let mut reg =
            AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(vec![]));
        let base = reg.resolved("claude-code").unwrap().clone();
        let mut row = proxied(base, Some(Some("2.0.0")));
        row.source = AcpAgentSource::Plugin {
            plugin_id: "acme".into(),
        };
        row.aliases.clear();
        row.spec.command = command.to_str().unwrap().into();
        row.spec.env_allowlist = None;
        reg.agents
            .retain(|_, agent| agent.paired_tool.as_deref() != Some("claude"));
        for (id, replaced, wrapped, (name, config_dir), deferred) in [
            ("claude", false, false, ("claude", "/opt/acme"), true),
            ("claude", false, false, ("claude", "rel/dir"), false),
            ("claude", false, false, ("other", "/opt/acme"), false),
            ("claude-code", false, false, ("claude", "/opt/acme"), true),
            ("claude", true, true, ("wrapper", "/opt/acme"), true),
            ("claude", true, true, ("claude", "/opt/acme"), false),
            ("claude", false, true, ("wrapper", "/opt/acme"), false),
            ("claude", false, true, ("claude", "/opt/acme"), false),
            ("acme", false, false, ("acme", "/opt/acme"), false),
        ] {
            row.id = id.into();
            row.paired_tool = Some(if id == "acme" { id } else { "claude" }.into());
            reg.agents.insert(row.id.clone(), row.clone());
            let mut config = crate::session::Config::default();
            let session = &mut config.session;
            if replaced {
                session.agent_acp_cmd = ["claude", "claude-code"]
                    .map(|name| (name.into(), "my-acme --acp".into()))
                    .into();
            }
            if wrapped {
                session.agent_detect_as = [("wrapper".into(), "claude".into())].into();
            }
            session.agent_config_dir = [(name.into(), config_dir.into())].into();
            let VersionCheck { issue, notes, .. } =
                check_version(&reg, &config, &unrestricted, None, &row, true).await;
            let label =
                format!("{id} {replaced} {wrapped} {name} {config_dir}: {issue:?} {notes:?}");
            assert_eq!(issue.is_none(), deferred, "{label}");
            assert_eq!(notes.len(), usize::from(deferred), "{label}");
            reg.agents.remove(&row.id);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn doctor_skips_the_minimum_of_a_plugin_row_no_session_runs() {
        let _app = crate::session::test_support::isolate_app_dir();
        let mut reg =
            AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(vec![]));
        let base = reg.resolved("claude-code").unwrap().clone();
        let mut row = own_adapter_row(&base, "claude-agent-acp", "0.1.0");
        row.source = AcpAgentSource::Plugin {
            plugin_id: "acme".into(),
        };
        reg.agents
            .retain(|_, agent| agent.paired_tool.as_deref() != Some("claude"));
        for (tool, commands, detect_as, allowed, skipped) in [
            ("acme", &[][..], None, None, false),
            ("acme", &["acme"], None, None, true),
            ("acme", &[], Some(("acme", "opencode")), None, true),
            ("acme", &["acme"], Some(("wrapper", "acme")), None, false),
            ("acmetool", &["acmetool"], None, None, false),
            ("acmetool", &["acme"], None, None, false),
            ("acmetool", &["acme", "acmetool"], None, None, true),
            ("aliased", &["acme", "aliased"], None, None, false),
            (
                "aliased",
                &["acme", "aliased", "acme-old"],
                None,
                None,
                true,
            ),
            (
                "aliased",
                &["acme", "aliased"],
                None,
                Some(&["acme", "aliased"][..]),
                true,
            ),
            (
                "aliased",
                &["acme", "aliased"],
                None,
                Some(&["acme-old"]),
                false,
            ),
            ("claude", &["claude"], None, None, false),
            ("claude", &["claude", "claude-code"], None, None, true),
        ] {
            row.id = if tool == "claude" { tool } else { "acme" }.into();
            row.aliases = Vec::from_iter((tool == "aliased").then(|| "acme-old".to_string()));
            row.paired_tool = Some(tool.into());
            reg.agents.insert(row.id.clone(), row.clone());
            let mut config = crate::session::Config::default();
            config.session.agent_acp_cmd = commands
                .iter()
                .map(|name| (name.to_string(), "my-acme --acp".to_string()))
                .collect();
            config.session.agent_detect_as = detect_as
                .iter()
                .map(|(name, base)| (name.to_string(), base.to_string()))
                .collect();
            let policy = AgentPolicy::for_test(allowed.is_some(), allowed.unwrap_or_default());
            let VersionCheck { issue, notes, .. } =
                check_version(&reg, &config, &policy, None, &row, true).await;
            let label =
                format!("{tool} {commands:?} {detect_as:?} {allowed:?}: {issue:?} {notes:?}");
            assert_eq!(issue.is_none(), skipped, "{label}");
            assert_eq!(notes.len(), usize::from(skipped), "{label}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn doctor_defers_a_pin_only_when_every_launch_runs_the_configured_command() {
        let _app = crate::session::test_support::isolate_app_dir();
        let unrestricted = AgentPolicy::for_test(false, &[]);
        let mut reg =
            AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(vec![]));
        let base = reg.resolved("omp").unwrap().clone();
        let mut row = proxied(own_adapter_row(&base, "omp", "1.0.0"), Some(Some("2.0.0")));
        row.source = AcpAgentSource::Plugin {
            plugin_id: "acme".into(),
        };
        row.id = "omp".into();
        for (aliases, command, deferred) in [
            (&[][..], "/opt/omp/bin/omp", true),
            (&[], "omp --verbose", false),
            (&[], "", false),
            (&["omp-old"], "/opt/omp/bin/omp", false),
        ] {
            row.aliases = aliases.iter().map(|alias| alias.to_string()).collect();
            reg.agents.insert(row.id.clone(), row.clone());
            let mut config = crate::session::Config {
                environment: vec!["ACME_OMP=1".into()],
                ..Default::default()
            };
            config.session.agent_command_override = [("omp".into(), command.into())].into();
            config.session.agent_config_dir = [("omp".into(), "/opt/omp".into())].into();
            let VersionCheck { issue, notes, .. } =
                check_version(&reg, &config, &unrestricted, None, &row, true).await;
            let label = format!("{aliases:?} {command:?}: {issue:?} {notes:?}");
            assert_eq!(issue.is_none(), deferred, "{label}");
            assert_eq!(notes.len(), usize::from(deferred), "{label}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn doctor_finds_an_adapters_cli_on_the_profiles_path() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("work-bin");
        std::fs::create_dir(&bin).unwrap();
        crate::session::test_support::write_stub_adapter(&bin, "codex");
        let _env = crate::session::test_support::isolate_home(tmp.path())
            .and_set("PATH", "/nonexistent")
            .and_unset(&["AOE_ACP_ADAPTERS_DIR", "CODEX_PATH"]);
        let _fixed = crate::acp::acp_client::skip_fixed_search_dirs();
        let registry = AgentRegistry::with_defaults();
        let policy = AgentPolicy::load();
        let row = registry.resolved("codex").unwrap();
        let mut config = crate::session::Config::default();
        for present in [false, true] {
            let entry = doctor_entry(&registry, &config, &policy, None, row).await;
            assert_eq!(entry.command_present, present);
            assert_eq!(entry.install_hint.is_none(), present);
            config.environment = vec![format!("PATH={}", bin.display())];
        }
    }

    #[test]
    fn doctor_rows_report_unavailable_and_fix_by_ownership() {
        let reg =
            AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(vec![]));
        let base = reg.resolved("claude-code").unwrap().clone();
        let plugin = own_adapter_row(&base, "acme-acp-aoe-test-absent", "1.2.3");
        let mut bare = plugin.clone();
        bare.id = "bare".into();
        bare.adapter = None;
        bare.spec.plugin_adapter = None;
        let mut unavailable = base.clone();
        unavailable.unavailable = Some("cannot launch".into());
        let cases = [
            ("bundled", &base, vec!["claude-code"], 0, 1),
            ("registry fallback name", &base, vec!["claude"], 0, 1),
            ("plugin adapter not on PATH", &plugin, vec!["acme"], 0, 1),
            ("named, no adapter, missing", &bare, vec!["bare"], 0, 0),
            ("unavailable", &unavailable, vec!["claude-code"], 1, 1),
            (
                "row command name",
                &bare,
                vec!["acme-acp-aoe-test-absent"],
                0,
                0,
            ),
        ];
        for (label, row, names, problems, installs) in cases {
            let resolve = |n: &str| reg.resolved(n).or(Some(row).filter(|r| r.answers_to(n)));
            let requested: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let plan = fix_plan(&[row], resolve, &requested, false).unwrap();
            assert_eq!(row_problems(row).len(), problems, "{label}");
            assert_eq!(plan.len(), installs, "{label}");
        }
        let plan = fix_plan(&[&plugin], |n| reg.resolved(n), &[], false).unwrap();
        assert_eq!(plan, [plugin.spec.adapter_ref().unwrap()]);
        let mut foreign = plugin.clone();
        foreign.spec.command = "pi-acp".into();
        foreign.spec.plugin_adapter.as_mut().unwrap().binary = "pi-acp".into();
        assert!(bundled_owner(&foreign).is_none() && bundled_owner(&base).is_some());
        let plan = fix_plan(&[&foreign], |_| None, &["pi-acp".into()], false).unwrap();
        assert_eq!(plan, [crate::acp::adapters::AdapterRef::Core("pi-acp")]);
        let resolve = |n: &str| Some(&foreign).filter(|r| r.answers_to(n));
        let plan = fix_plan(
            &[&foreign],
            resolve,
            std::slice::from_ref(&foreign.id),
            false,
        )
        .unwrap();
        let own = foreign.spec.adapter_ref().unwrap();
        assert!(matches!(own, crate::acp::adapters::AdapterRef::Plugin(_)));
        assert_eq!(plan, [own]);
        let mut clash = bare.clone();
        clash.id = "claude-agent-acp".into();
        let resolve = |n: &str| Some(&clash).filter(|r| r.answers_to(n));
        let ambiguous = fix_plan(&[&clash], resolve, &["claude-agent-acp".into()], false);
        assert!(ambiguous.unwrap_err().contains("acme-acp-aoe-test-absent"));
        let mut shadow = plugin.clone();
        shadow.id = "claude-agent-acp".into();
        shadow.spec.plugin_adapter.as_mut().unwrap().agent_id = shadow.id.clone();
        let adapter = shadow.spec.adapter_ref().unwrap();
        let command = adapter.install_command();
        let selector = command.rsplit(' ').next().unwrap().to_string();
        let resolve = |n: &str| Some(&shadow).filter(|r| r.answers_to(n));
        let plan = fix_plan(&[&shadow], resolve, &[selector], false).unwrap();
        assert_eq!(plan, [adapter]);
        // So does the built-in's, past the plugin agent of the same id.
        let core = crate::acp::adapters::AdapterRef::Core("claude-agent-acp");
        let command = core.install_command();
        let selector = command.rsplit(' ').next().unwrap().to_string();
        let plan = fix_plan(&[&shadow], resolve, &[selector], false).unwrap();
        assert_eq!(plan, [core]);
        assert_eq!(row_problems(&unavailable), ["cannot launch"]);
        let opencode = reg.resolved("opencode").unwrap();
        for (row, part) in [
            (&bare, bare.spec.command.as_str()),
            (opencode, install_hint_for("opencode").unwrap()),
        ] {
            let hint = install_hint(row, &crate::session::Config::default());
            assert!(
                hint.as_deref().is_some_and(|h| h.contains(part)),
                "{}: {hint:?}",
                row.id
            );
        }
    }
}
