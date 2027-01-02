//! CLI argument definitions for documentation generation

use clap::{Parser, Subcommand};
use clap_complete::Shell;

use super::acp::AcpCommands;
use super::add::AddArgs;
use super::cityhall::CityHallCommands;
use super::extract_session_id::ExtractSessionIdArgs;
use super::group::GroupCommands;
use super::hooks::HooksCommands;
use super::init::InitArgs;
use super::killall::KillallArgs;
use super::list::ListArgs;
use super::log_level::LogLevelArgs;
use super::logs::LogsArgs;
use super::mcp::McpCommands;
use super::pair::PairArgs;
use super::plugin::PluginCommands;
use super::profile::ProfileCommands;
use super::project::ProjectCommands;
use super::ps::PsArgs;
use super::remove::RemoveArgs;
use super::sandbox::SandboxCommands;
use super::send::SendArgs;
use super::serve::ServeArgs;
use super::service::ServiceArgs;
use super::session::SessionCommands;
use super::settings::SettingsCommands;
use super::setup::SetupArgs;
use super::skill::SkillCommands;
use super::sounds::SoundsCommands;
use super::status::StatusArgs;
use super::suggest::SuggestArgs;
use super::telemetry::TelemetryCommands;
use super::theme::ThemeCommands;
use super::tmux::TmuxCommands;
use super::uninstall::UninstallArgs;
use super::update::UpdateArgs;
use super::url::UrlArgs;
use super::worktree::WorktreeCommands;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(name = "aoe")]
#[command(about = "Terminal session manager for AI coding agents")]
#[command(version = VERSION)]
#[command(
    long_about = "Agent of Empires (aoe) is a terminal session manager that uses tmux to help \
    you manage and monitor AI coding agents like Claude Code and OpenCode.\n\n\
    Run without arguments to launch the TUI dashboard.\n\n\
    Use `aoe plugin commands` to list CLI commands from the selected Daemon."
)]
pub struct Cli {
    /// Profile to use (separate workspace with its own sessions). Commands that
    /// consume or create profile state require an existing profile: an unknown
    /// name is refused, not created (make one with `aoe profile create`).
    /// Profile-independent commands such as `list --all` and `serve --stop`
    /// ignore it. `AGENT_OF_EMPIRES_PROFILE` names one too, and an explicit
    /// `-p` wins over it.
    // No env attribute: explicit and environment profiles are tracked separately.
    #[arg(short = 'p', long, global = true)]
    pub profile: Option<String>,

    /// Select a Daemon endpoint for commands that use the Daemon API, or for the TUI.
    ///
    /// Explicit endpoints and `AOE_DAEMON_URL` never fall back to local storage
    /// or start a local daemon. Authenticate with `AOE_DAEMON_TOKEN` or
    /// `AOE_DAEMON_PASSPHRASE`. An unauthenticated daemon needs neither.
    /// See the HTTP API reference for transport and authentication rules.
    // Keep the explicit flag separate from the optional environment endpoint.
    #[arg(long, global = true, value_parser = parse_daemon_url)]
    pub daemon_url: Option<String>,

    /// Disable local Daemon autostart
    ///
    /// Without a Daemon, Daemon-backed CLI commands fail and the local TUI
    /// shows start and reconnect guidance.
    ///
    /// Also read from `AOE_NO_AUTOSTART=1`. Has no effect with `--daemon-url`
    /// or `AOE_DAEMON_URL`, which never start a daemon.
    #[arg(
        long,
        global = true,
        env = "AOE_NO_AUTOSTART",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub no_autostart: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

fn parse_daemon_url(value: &str) -> Result<String, &'static str> {
    if value.trim().is_empty() {
        return Err("invalid_endpoint: daemon endpoint must not be empty");
    }
    Ok(value.to_owned())
}

#[derive(Subcommand)]
pub enum Commands {
    /// Add a new session
    Add(Box<AddArgs>),

    /// List supported agents and their install status
    Agents(crate::cli::agents::AgentsArgs),

    /// Initialize .agent-of-empires/config.toml in a repository
    Init(InitArgs),

    /// Configure the default Structured view in one run: Pi through the
    /// `pi-acp` adapter, structured view as the new-session default. Never
    /// overwrites a value you set.
    Setup(SetupArgs),

    /// List all sessions
    #[command(alias = "ls")]
    List(ListArgs),

    /// Show a substrate-agnostic runtime view of in-flight sessions
    /// (tmux agent panes and ACP structured-view workers), one row each.
    Ps(PsArgs),

    /// View the configured AoE log file with a pretty viewer
    Logs(LogsArgs),

    /// Get or set the running daemon's log filter at runtime.
    /// Pass a bare level (debug/info/...) for the safe expansion, or
    /// `--filter <expr>` for raw EnvFilter syntax. `--get` prints the
    /// current filter. Changes are ephemeral and lost on daemon restart.
    LogLevel(LogLevelArgs),

    /// Remove a session
    #[command(alias = "rm")]
    Remove(RemoveArgs),

    /// Send a message to a running agent session
    Send(SendArgs),

    /// Suggest a session: it shows under Suggested sessions until started or dismissed
    Suggest(SuggestArgs),

    /// Show session status summary
    ///
    /// JSON takes precedence over quiet, which takes precedence over verbose.
    Status(StatusArgs),

    /// Force-stop everything aoe is running: the serve daemon, all agent
    /// workers, and all aoe tmux sessions. Destructive and unprompted.
    Killall(KillallArgs),

    /// Internal: trap for `aoe stop`, which is not a command in aoe (stopping
    /// is always scoped to a noun). Redirects users to `session stop`,
    /// `acp stop`, `serve --stop`, or `killall`. Hidden from help.
    #[command(name = "stop", hide = true)]
    Stop {
        /// Swallow any args the user typed (e.g. a session id) so the trap
        /// fires instead of clap erroring on an unexpected positional.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Manage session lifecycle (start, stop, attach, etc.)
    Session {
        #[command(subcommand)]
        command: SessionCommands,
    },

    /// Manage groups for organizing sessions
    Group {
        #[command(subcommand)]
        command: GroupCommands,
    },

    /// Manage plugins (list, info, enable, disable, install, update, uninstall)
    Plugin {
        #[command(subcommand)]
        command: PluginCommands,
    },

    /// Manage profiles (separate workspaces)
    Profile {
        #[command(subcommand)]
        command: Option<ProfileCommands>,
    },

    /// Manage the project registry used by multi-repo session pickers
    Project {
        #[command(subcommand)]
        command: ProjectCommands,
    },

    /// Clean up sandbox agent stores and log in sandboxed agents
    Sandbox {
        #[command(subcommand)]
        command: SandboxCommands,
    },

    /// Manage git worktrees for parallel development
    Worktree {
        #[command(subcommand)]
        command: WorktreeCommands,
    },

    /// tmux integration utilities
    Tmux {
        #[command(subcommand)]
        command: TmuxCommands,
    },

    /// Test the built-in sound effects
    Sounds {
        #[command(subcommand)]
        command: SoundsCommands,
    },

    /// Manage color themes (list, export, customize)
    Theme {
        #[command(subcommand)]
        command: ThemeCommands,
    },

    /// Inspect resolved settings and their provenance
    Settings {
        #[command(subcommand)]
        command: SettingsCommands,
    },

    /// Export and apply the CityHall config bundle (settings, projects, MCP servers, plugins)
    Cityhall {
        #[command(subcommand)]
        command: CityHallCommands,
    },

    /// Manage anonymous opt-in usage telemetry
    Telemetry {
        #[command(subcommand)]
        command: TelemetryCommands,
    },

    /// Inspect the effective MCP server set (provenance, conflicts, drift)
    Mcp {
        #[command(subcommand)]
        command: McpCommands,
    },

    /// Query and manage agent skills
    Skill {
        #[command(subcommand)]
        command: SkillCommands,
    },

    /// Let AoE write agent hooks into each agent's own config, for every
    /// agent and every profile
    Hooks {
        #[command(subcommand)]
        command: HooksCommands,
    },

    /// Start the aoe daemon: REST/WebSocket API, plus the web dashboard in
    /// builds that embed it
    Serve(ServeArgs),

    /// Control the background aoe daemon; `start` is `aoe serve --no-open`, the
    /// other verbs are its `--stop`, `--status` and `--restart` flags
    Daemon {
        #[command(subcommand)]
        command: DaemonCommands,
    },

    /// Print the URL of a running `aoe serve` daemon
    Url(UrlArgs),

    /// Manage the ACP structured-view workers (doctor, ps, logs, prompt, approve, ...).
    Acp {
        #[command(subcommand)]
        command: AcpCommands,
    },

    /// Internal: per-acp-worker shim spawned by `aoe serve`. Owns the
    /// agent subprocess and outlives the daemon so workers survive
    /// `aoe serve --stop`. Hidden from help.
    #[command(name = "__acp-runner", hide = true)]
    AcpRunner(Box<crate::process::runner::AcpRunnerArgs>),

    /// Internal: own the native Prime daemon and its frontend.
    #[command(name = "__prime-agent", hide = true)]
    PrimeRunner(crate::process::prime::PrimeRunnerArgs),

    /// Internal: extract Claude's `session_id` from a hook stdin payload
    /// and write it to the sidecar file. Spawned by the host-side
    /// `SessionStart`/`UserPromptSubmit` hook. Hidden from help.
    #[command(name = "__extract-session-id", hide = true)]
    ExtractSessionId(ExtractSessionIdArgs),

    /// Install the Daemon as a login service (launchd or systemd)
    Service(ServiceArgs),

    /// Make or answer a one-time code that adds a device
    Pair(PairArgs),

    /// Uninstall Agent of Empires
    Uninstall(UninstallArgs),

    /// Update aoe to the latest release
    Update(UpdateArgs),

    /// Run pending migrations or restore complete original lifecycle authority.
    /// Stop the daemon with `aoe serve --stop` first. By default, also move
    /// eligible sandbox stores and retry deferred ownership recovery.
    Migrate(crate::cli::migrate::MigrateArgs),

    /// Generate shell completions
    Completion {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Subcommand, Clone, Copy)]
pub enum DaemonCommands {
    /// Start the daemon in the background without opening a browser (`aoe serve --no-open`);
    /// a service manager or container init that owns this process keeps it in the foreground
    Start,
    /// Stop the running daemon (`aoe serve --stop`)
    Stop,
    /// Print the daemon's PID, mode, URLs and log path, or remote reachability with `AOE_DAEMON_URL` (`aoe serve --status`)
    Status,
    /// Restart the daemon with its persisted launch config (`aoe serve --restart`)
    Restart,
}

impl Commands {
    /// Rewrites `aoe daemon <verb>` into the equivalent `aoe serve` command so
    /// both spellings share every startup and gating path.
    pub fn resolve_daemon_alias(self) -> Self {
        let Commands::Daemon { command } = self else {
            return self;
        };
        let argv: &[&str] = match command {
            // A service-style start, like the deprecated `--daemon`: no browser tab.
            DaemonCommands::Start => &["serve", "--no-open"],
            DaemonCommands::Stop => &["serve", "--stop"],
            DaemonCommands::Status => &["serve", "--status"],
            DaemonCommands::Restart => &["serve", "--restart"],
        };
        let args = ServeCli::parse_from(argv).args;
        Commands::Serve(args)
    }
}

#[derive(Parser)]
struct ServeCli {
    #[command(flatten)]
    args: ServeArgs,
}

/// Whether a parsed command counts as interactive CLI usage telemetry.
pub fn records_cli_usage(command: Option<&Commands>) -> bool {
    !matches!(
        command,
        Some(Commands::Agents(args)) if args.internal_catalog
    )
}

pub fn command_name(command: &Commands) -> Option<&'static str> {
    Some(match command {
        Commands::Add(_) => "add",
        Commands::Agents { .. } => "agents",
        Commands::Init(_) => "init",
        Commands::Setup(_) => "setup",
        Commands::List(_) => "list",
        Commands::Ps(_) => "ps",
        Commands::Logs(_) => "logs",
        Commands::LogLevel(_) => "log_level",
        Commands::Remove(_) => "remove",
        Commands::Send(_) => "send",
        Commands::Suggest(_) => "suggest",
        Commands::Status(_) => "status",
        Commands::Killall(_) => "killall",
        Commands::Daemon { .. } => "daemon",
        Commands::Stop { .. } => return None,
        Commands::Session { .. } => "session",
        Commands::Group { .. } => "group",
        Commands::Plugin { .. } => "plugin",
        Commands::Profile { .. } => "profile",
        Commands::Project { .. } => "project",
        Commands::Sandbox { .. } => "sandbox",
        Commands::Worktree { .. } => "worktree",
        Commands::Tmux { .. } => "tmux",
        Commands::Sounds { .. } => "sounds",
        Commands::Theme { .. } => "theme",
        Commands::Settings { .. } => "settings",
        Commands::Cityhall { .. } => "cityhall",
        Commands::Telemetry { .. } => "telemetry",
        Commands::Mcp { .. } => "mcp",
        Commands::Skill { .. } => "skill",
        Commands::Hooks { .. } => "hooks",
        Commands::Serve(_) => "serve",
        Commands::Service(_) => "service",
        Commands::Pair(_) => "pair",
        Commands::Url(_) => "url",
        Commands::Acp { .. } => "acp",
        Commands::AcpRunner(_) | Commands::PrimeRunner(_) => return None,
        Commands::ExtractSessionId(_) => return None,
        Commands::Uninstall(_) => "uninstall",
        Commands::Update(_) => "update",
        Commands::Migrate(_) => "migrate",
        Commands::Completion { .. } => "completion",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn explicit_daemon_endpoint_rejects_empty_overrides() {
        for value in ["", " \t"] {
            let error = Cli::try_parse_from([
                "aoe",
                "--daemon-url",
                value,
                "plugin",
                "uninstall",
                "acme.example",
            ])
            .err()
            .expect("empty explicit endpoint must not select the local Daemon");
            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
        }
    }

    #[test]
    fn internal_catalog_requests_do_not_count_as_cli_usage() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
        assert!(records_cli_usage(
            parse(&["aoe", "agents", "--json"]).as_ref()
        ));
        assert!(records_cli_usage(parse(&["aoe", "list"]).as_ref()));
        assert!(!records_cli_usage(
            parse(&["aoe", "agents", "--json", "--internal-catalog"]).as_ref()
        ));
    }

    #[test]
    fn daemon_verbs_resolve_to_the_serve_lifecycle_flags() {
        for (verb, expect) in [
            ("start", &["aoe", "serve", "--no-open"][..]),
            ("stop", &["aoe", "serve", "--stop"]),
            ("status", &["aoe", "serve", "--status"]),
            ("restart", &["aoe", "serve", "--restart"]),
        ] {
            let alias = Cli::try_parse_from(["aoe", "daemon", verb]).expect("parse");
            let Some(Commands::Serve(got)) = alias.command.map(Commands::resolve_daemon_alias)
            else {
                panic!("daemon {verb} did not resolve to serve");
            };
            let Some(Commands::Serve(want)) = Cli::try_parse_from(expect).expect("parse").command
            else {
                unreachable!()
            };
            assert_eq!(
                (
                    got.daemon,
                    got.foreground,
                    got.no_open,
                    got.stop,
                    got.status,
                    got.restart
                ),
                (
                    want.daemon,
                    want.foreground,
                    want.no_open,
                    want.stop,
                    want.status,
                    want.restart
                ),
                "daemon {verb}"
            );
            assert_eq!(got.resolved_port(), want.resolved_port());
            assert_eq!(got.host, want.host);
        }
    }
}
