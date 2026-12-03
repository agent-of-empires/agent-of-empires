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
use super::plugin::PluginCommands;
use super::profile::ProfileCommands;
use super::project::ProjectCommands;
use super::ps::PsArgs;
use super::remove::RemoveArgs;
use super::sandbox::SandboxCommands;
use super::send::SendArgs;
use super::serve::ServeArgs;
use super::session::SessionCommands;
use super::settings::SettingsCommands;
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
    Run without arguments to launch the TUI dashboard."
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

    /// Open the full remote AoE interface through an SSH host alias. The client
    /// keeps clipboard access local and never starts or exposes a remote daemon.
    #[arg(long, value_parser = parse_remote_host, conflicts_with_all = ["daemon_url", "profile"])]
    pub remote: Option<String>,

    /// Absolute daemon Unix socket on the SSH host. By default, discover the
    /// standard Linux socket using the remote user's XDG_CONFIG_HOME or HOME.
    #[arg(long, requires = "remote")]
    pub remote_socket: Option<std::path::PathBuf>,

    /// Host-side AoE UI binary. Defaults to ~/.local/lib/aoe-remote/aoe, then aoe on PATH.
    #[arg(long, requires = "remote", conflicts_with = "remote_picker")]
    pub remote_binary: Option<std::path::PathBuf>,

    /// Use the API-only session picker instead of the full host interface.
    #[arg(long, requires = "remote")]
    pub remote_picker: bool,

    /// Fail instead of starting a local daemon when none is running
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

fn parse_remote_host(value: &str) -> Result<String, &'static str> {
    if value.is_empty()
        || value.starts_with('-')
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._@[]:%".contains(&c))
    {
        return Err("use an SSH host alias or user@host, not SSH options or a command");
    }
    Ok(value.to_owned())
}

#[derive(Subcommand)]
pub enum Commands {
    /// Add a new session
    Add(Box<AddArgs>),

    /// List supported agents and their install status
    Agents {
        #[command(subcommand)]
        command: Option<crate::cli::agents::AgentsCommand>,
    },

    /// Initialize .agent-of-empires/config.toml in a repository
    Init(InitArgs),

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

    /// Export and apply the CityHall config bundle (settings, projects, MCP servers)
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

    /// Control the background aoe daemon; each verb is the matching `aoe serve`
    /// flag (`--daemon`, `--stop`, `--status`, `--restart`)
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
    /// Start the daemon in the background (`aoe serve --daemon`)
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
        let flag = match command {
            DaemonCommands::Start => "--daemon",
            DaemonCommands::Stop => "--stop",
            DaemonCommands::Status => "--status",
            DaemonCommands::Restart => "--restart",
        };
        let args = ServeCli::parse_from(["serve", flag]).args;
        Commands::Serve(args)
    }
}

#[derive(Parser)]
struct ServeCli {
    #[command(flatten)]
    args: ServeArgs,
}

pub const CLI_COMMAND_NAMES: &[&str] = &[
    "add",
    "agents",
    "init",
    "list",
    "ps",
    "logs",
    "log_level",
    "remove",
    "send",
    "suggest",
    "status",
    "killall",
    "daemon",
    "session",
    "group",
    "plugin",
    "profile",
    "project",
    "sandbox",
    "worktree",
    "tmux",
    "sounds",
    "theme",
    "settings",
    "cityhall",
    "telemetry",
    "mcp",
    "skill",
    "hooks",
    "serve",
    "url",
    "acp",
    "uninstall",
    "update",
    "migrate",
    "completion",
];

pub fn command_name(command: &Commands) -> Option<&'static str> {
    Some(match command {
        Commands::Add(_) => "add",
        Commands::Agents { .. } => "agents",
        Commands::Init(_) => "init",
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
    #[test]
    fn ssh_remote_accepts_a_host_and_refuses_ambiguous_endpoints() {
        use clap::Parser;
        assert!(super::Cli::try_parse_from(["aoe", "--remote", "devbox"]).is_ok());
        for args in [
            vec!["aoe", "--remote", "-bad"],
            vec!["aoe", "--remote", "host;command"],
            vec!["aoe", "--remote", "devbox", "--daemon-url", "https://other"],
        ] {
            assert!(super::Cli::try_parse_from(args).is_err());
        }
    }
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
    fn daemon_verbs_resolve_to_the_serve_lifecycle_flags() {
        for (verb, expect) in [
            ("start", "--daemon"),
            ("stop", "--stop"),
            ("status", "--status"),
            ("restart", "--restart"),
        ] {
            let alias = Cli::try_parse_from(["aoe", "daemon", verb]).expect("parse");
            let Some(Commands::Serve(got)) = alias.command.map(Commands::resolve_daemon_alias)
            else {
                panic!("daemon {verb} did not resolve to serve");
            };
            let Some(Commands::Serve(want)) = Cli::try_parse_from(["aoe", "serve", expect])
                .expect("parse")
                .command
            else {
                unreachable!()
            };
            assert_eq!(
                (got.daemon, got.stop, got.status, got.restart),
                (want.daemon, want.stop, want.status, want.restart),
                "daemon {verb}"
            );
            assert_eq!(got.resolved_port(), want.resolved_port());
            assert_eq!(got.host, want.host);
        }
    }

    #[test]
    fn command_name_is_allowlisted_and_identifier_safe() {
        let cases: &[(&[&str], &str)] = &[
            (&["aoe", "add", "demo"], "add"),
            (&["aoe", "agents"], "agents"),
            (&["aoe", "ls"], "list"), // alias collapses to canonical
            (&["aoe", "rm", "demo"], "remove"),
            (&["aoe", "session", "current"], "session"),
            (&["aoe", "telemetry", "status"], "telemetry"),
            (&["aoe", "update"], "update"),
            (&["aoe", "completion", "bash"], "completion"),
        ];
        for (argv, expected) in cases {
            let cli = Cli::try_parse_from(*argv).expect("parse");
            let name = command_name(cli.command.as_ref().expect("command")).expect("named");
            assert_eq!(name, *expected, "argv {argv:?}");
            assert!(
                CLI_COMMAND_NAMES.contains(&name),
                "`{name}` missing from CLI_COMMAND_NAMES"
            );
            assert!(
                name.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "`{name}` is not an identifier-safe token"
            );
        }
        let cli = Cli::try_parse_from(["aoe", "__extract-session-id"]).expect("parse");
        assert_eq!(command_name(cli.command.as_ref().expect("command")), None);
    }

    #[test]
    fn allowlist_covers_every_visible_subcommand() {
        use clap::CommandFactory;
        let visible: Vec<String> = Cli::command()
            .get_subcommands()
            .filter(|s| !s.is_hide_set())
            .map(|s| s.get_name().replace('-', "_"))
            .collect();
        assert!(!visible.is_empty(), "expected visible subcommands");
        for name in &visible {
            assert!(
                CLI_COMMAND_NAMES.contains(&name.as_str()),
                "visible subcommand `{name}` is missing from CLI_COMMAND_NAMES; \
                 it would be silently dropped from cli_usage telemetry"
            );
        }
    }

    #[test]
    fn restart_tool_and_switch_account_parse() {
        let Commands::Session {
            command: crate::cli::session::SessionCommands::Restart(args),
        } = Cli::try_parse_from([
            "aoe",
            "session",
            "restart",
            "demo",
            "--tool",
            "claude-b",
            "--to-profile",
            "work",
        ])
        .expect("parse")
        .command
        .expect("command")
        else {
            panic!("not a session restart");
        };
        assert_eq!(args.identifier.as_deref(), Some("demo"));
        assert_eq!(args.tool.as_deref(), Some("claude-b"));
        assert_eq!(args.to_profile.as_deref(), Some("work"));

        for argv in [
            ["aoe", "session", "restart", "--all", "--tool", "claude-b"],
            ["aoe", "session", "restart", "--tool", "claude-b", "--all"],
        ] {
            assert!(Cli::try_parse_from(argv).is_err(), "{argv:?}");
        }

        let Commands::Acp {
            command: crate::cli::acp::AcpCommands::SwitchAccount { session, tool },
        } = Cli::try_parse_from(["aoe", "acp", "switch-account", "abc123", "claude-b"])
            .expect("parse")
            .command
            .expect("command")
        else {
            panic!("not a switch-account");
        };
        assert_eq!((session.as_str(), tool.as_str()), ("abc123", "claude-b"));
        assert!(Cli::try_parse_from(["aoe", "acp", "switch-account", "abc123"]).is_err());
    }
}
