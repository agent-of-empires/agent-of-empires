//! Parse plugin aliases against one catalog from the selected Daemon.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io::{self, Write};
use std::time::Duration;

use clap::{Arg, Args, Command, CommandFactory, Subcommand};
use reqwest::StatusCode;
use tokio::time::{timeout_at, Instant};

use crate::acp::client::discovery::{discover_local, remote_endpoint, DiscoveryError};
use crate::acp::client::{HttpClient, HttpError, ManagerError};
use crate::daemon::{
    plugin_cli_argv_fits, ApiErrorCode, DaemonClient, DaemonClientError, DaemonEndpoint,
    PluginCliContext, PluginCliGroup, PluginCliInvocation, PluginCliRequest, PluginCommandCatalog,
    PluginCommandEntry, PLUGIN_CLI_VERSION,
};

use super::Cli;

const DISCOVERY_BUDGET: Duration = Duration::from_secs(5);
const FAILED: i32 = 125;
const INTERRUPTED: i32 = 130;
const UNKNOWN: &str = "The command's outcome is unknown.";

#[derive(Subcommand)]
pub enum CliCommands {
    /// List CLI commands from the selected Daemon, or show help for a plugin alias
    Commands {
        /// Flat verb or command group to show help for
        verb: Option<String>,
        /// Group member to show help for
        leaf: Option<String>,
    },
    /// Run a plugin command by its declared identity on the selected Daemon
    Run(RunArgs),
}

#[derive(Args)]
pub struct RunArgs {
    /// Plugin ID
    #[arg(value_parser = clap::builder::NonEmptyStringValueParser::new())]
    plugin_id: String,
    /// Command ID
    #[arg(value_parser = clap::builder::NonEmptyStringValueParser::new())]
    command_id: String,
    /// Session ID, required only for a session-context command
    #[arg(long)]
    session: Option<String>,
    /// Arguments forwarded to the plugin after --
    #[arg(last = true)]
    argv: Vec<String>,
}

enum Alias<'a> {
    Group {
        help: &'a PluginCliGroup,
        leaves: BTreeMap<&'a str, &'a PluginCommandEntry>,
    },
    Flat(&'a PluginCommandEntry),
}

type Aliases<'a> = BTreeMap<&'a str, Alias<'a>>;

fn aliases<'a>(core: &Command, catalog: &'a PluginCommandCatalog) -> Aliases<'a> {
    let reserved: HashSet<_> = core
        .get_subcommands()
        .flat_map(|cmd| std::iter::once(cmd.get_name()).chain(cmd.get_all_aliases()))
        .chain(std::iter::once("help"))
        .collect();
    let mut entries: Vec<_> = catalog
        .commands
        .iter()
        .filter_map(|entry| {
            let cli = entry.cli.as_ref().filter(|cli| cli.supports_v1())?;
            let valid = |verb: &str| {
                !verb.is_empty()
                    && verb != "help"
                    && !verb.starts_with('-')
                    && !verb.starts_with("__")
                    && !verb.chars().any(|c| c.is_whitespace() || c.is_control())
            };
            (valid(&cli.verb) && cli.group.as_ref().is_none_or(|group| valid(&group.verb)))
                .then_some((entry, cli))
        })
        .collect();
    entries.sort_unstable_by(|(a, _), (b, _)| (&a.plugin_id, &a.id).cmp(&(&b.plugin_id, &b.id)));

    let mut aliases = BTreeMap::new();
    for (entry, cli) in &entries {
        if let Some(group) = &cli.group {
            if !reserved.contains(group.verb.as_str()) {
                let Alias::Group { leaves, .. } = aliases
                    .entry(group.verb.as_str())
                    .or_insert_with(|| Alias::Group {
                        help: group,
                        leaves: BTreeMap::new(),
                    })
                else {
                    unreachable!("groups are inserted before flat aliases")
                };
                leaves.entry(cli.verb.as_str()).or_insert(entry);
            }
        }
    }
    for (entry, cli) in entries {
        if cli.group.is_none() && !reserved.contains(cli.verb.as_str()) {
            aliases
                .entry(cli.verb.as_str())
                .or_insert(Alias::Flat(entry));
        }
    }
    aliases
}

fn session_arg() -> Arg {
    Arg::new("session")
        .long("session")
        .value_name("ID")
        .help("Session ID, required only for a session-context command")
}

fn graft(mut core: Command, aliases: &Aliases<'_>) -> Command {
    let leaf = |verb: &str, entry: &PluginCommandEntry| {
        let mut command = Command::new(verb.to_owned())
            .about(entry.title.clone())
            .after_help(format!("Plugin command: {} {}", entry.plugin_id, entry.id))
            .arg(session_arg())
            .arg(Arg::new("argv").value_name("ARG").last(true).num_args(0..));
        if !entry.description.is_empty() {
            command = command.long_about(entry.description.clone());
        }
        command
    };
    for (&verb, alias) in aliases {
        core = core.subcommand(match alias {
            Alias::Flat(entry) => leaf(verb, entry),
            Alias::Group { help, leaves } => Command::new(verb.to_owned())
                .about(help.about.clone())
                .arg_required_else_help(true)
                .subcommand_required(true)
                .subcommands(leaves.iter().map(|(verb, entry)| leaf(verb, entry))),
        });
    }
    core
}

fn print_parse_error(error: &clap::Error, code: i32) -> i32 {
    let _ = error.print();
    if error.use_stderr() {
        code
    } else {
        0
    }
}

/// The core parse failed. Probe only for an unknown first verb, not for core argument errors.
pub fn handle_parse_error(args: &[OsString], error: clap::Error) -> i32 {
    if !error.use_stderr() {
        return print_parse_error(&error, error.exit_code());
    }
    let core = Cli::command();
    let parsed = core
        .clone()
        .allow_external_subcommands(true)
        .try_get_matches_from(args);
    let external = parsed.as_ref().ok().and_then(|root| {
        let (verb, tail) = root.subcommand()?;
        (verb != "help" && core.find_subcommand(verb).is_none()).then_some((root, verb, tail))
    });
    let Some((root, verb, tail)) = external else {
        // Partial matches select the failure exit only. Never dispatch a partial parse.
        let run = core
            .mut_arg("daemon_url", |arg| {
                arg.value_parser(clap::value_parser!(OsString))
            })
            .mut_arg("profile", |arg| {
                arg.value_parser(clap::value_parser!(OsString))
            })
            .mut_arg("no_autostart", |arg| {
                arg.action(clap::ArgAction::Set)
                    .num_args(0..=1)
                    .require_equals(true)
                    .default_missing_value("1")
                    .value_parser(clap::value_parser!(OsString))
            })
            .ignore_errors(true)
            .try_get_matches_from(args)
            .ok()
            .and_then(|matches| {
                matches
                    .subcommand_matches("plugin")
                    .map(|plugin| plugin.subcommand_name() == Some("run"))
            })
            .unwrap_or(false);
        return print_parse_error(&error, if run { FAILED } else { error.exit_code() });
    };
    let url = root.get_one::<String>("daemon_url").map(String::as_str);
    let tail = tail.try_get_raw("").ok().flatten().into_iter().flatten();
    let (url, explicit_help) = match alias_selection(url, tail) {
        Ok(selection) => selection,
        Err(message) => return failure(message, false),
    };
    let submitted = &Cell::new(false);
    run_cli(interruptible(submitted, async move {
        let (client, catalog) = match catalog(url, false).await {
            Ok(selection) => selection,
            Err(failure) => {
                if !explicit_help {
                    let _ = error.print();
                }
                super::output::diagnostic(format_args!(
                    "Could not check the selected Daemon's plugin command catalog: {failure}"
                ));
                return if explicit_help {
                    FAILED
                } else {
                    error.exit_code()
                };
            }
        };
        let aliases = aliases(&core, &catalog);
        if !aliases.contains_key(verb) {
            return print_parse_error(&error, error.exit_code());
        }
        let mut matches = match graft(core, &aliases).try_get_matches_from(args) {
            Ok(matches) => matches,
            Err(error) => return print_parse_error(&error, FAILED),
        };
        let (verb, mut sub) = matches.remove_subcommand().expect("parsed plugin alias");
        let entry = match &aliases[verb.as_str()] {
            Alias::Flat(entry) => *entry,
            Alias::Group { leaves, .. } => {
                let (leaf, matched) = sub.remove_subcommand().expect("parsed group member");
                sub = matched;
                leaves[leaf.as_str()]
            }
        };
        let session = sub.remove_one::<String>("session");
        let argv = sub
            .remove_many::<String>("argv")
            .into_iter()
            .flatten()
            .collect();
        invoke(&client, entry, session, argv, submitted).await
    }))
}

fn alias_selection<'a>(
    mut url: Option<&'a str>,
    mut tail: impl Iterator<Item = &'a OsStr>,
) -> Result<(Option<&'a str>, bool), &'static str> {
    let mut help = false;
    while let Some(arg) = tail.next() {
        let bytes = arg.as_encoded_bytes();
        let value = match bytes {
            b"--" => break,
            b"--help" | b"-h" => {
                help = true;
                continue;
            }
            b"--daemon-url" => tail
                .next()
                .map(OsStr::as_encoded_bytes)
                .filter(|value| !value.starts_with(b"-")),
            _ => match bytes.strip_prefix(b"--daemon-url=") {
                Some(value) => Some(value),
                None => continue,
            },
        };
        let value = value
            .and_then(|value| std::str::from_utf8(value).ok())
            .filter(|value| !value.trim().is_empty())
            .ok_or("Supply a valid URL to --daemon-url.")?;
        if url.replace(value).is_some() {
            return Err("Supply --daemon-url only once.");
        }
    }
    Ok((url, help))
}

pub async fn run_explicit(command: CliCommands, url: Option<&str>, no_autostart: bool) -> i32 {
    let submitted = &Cell::new(false);
    interruptible(submitted, async move {
        let allow_start = !no_autostart && matches!(&command, CliCommands::Run(_));
        if let CliCommands::Run(args) = &command {
            if !plugin_cli_argv_fits(&args.argv) {
                return failure("Use at most 128 arguments totaling 16 KiB.", false);
            }
        }
        let (client, catalog) = match catalog(url, allow_start).await {
            Ok(selection) => selection,
            Err(error) => {
                super::output::diagnostic(format_args!(
                    "Could not read the selected Daemon's plugin command catalog: {error}"
                ));
                return FAILED;
            }
        };
        match command {
            CliCommands::Run(args) => {
                let Some(entry) = catalog
                    .commands
                    .iter()
                    .find(|entry| entry.plugin_id == args.plugin_id && entry.id == args.command_id)
                else {
                    return failure(
                        "The selected Daemon has no active plugin command with that identity.",
                        false,
                    );
                };
                invoke(&client, entry, args.session, args.argv, submitted).await
            }
            CliCommands::Commands { verb, leaf } => {
                let core = Cli::command();
                let aliases = aliases(&core, &catalog);
                if let Some(verb) = verb.as_deref() {
                    let Some(alias) = aliases.get(verb) else {
                        return failure(
                            "The selected Daemon has no plugin alias with that name.",
                            false,
                        );
                    };
                    if let Some(leaf) = leaf.as_deref() {
                        let Alias::Group { leaves, .. } = alias else {
                            return failure(
                                "A flat plugin alias does not take a group member.",
                                false,
                            );
                        };
                        if !leaves.contains_key(leaf) {
                            return failure(
                                "The selected Daemon has no plugin group member with that name.",
                                false,
                            );
                        }
                    }
                    let args = ["aoe", verb]
                        .into_iter()
                        .chain(leaf.as_deref())
                        .chain(["--help"]);
                    match graft(core, &aliases).try_get_matches_from(args) {
                        Err(error) => print_parse_error(&error, FAILED),
                        Ok(_) => unreachable!("a validated alias path ends in --help"),
                    }
                } else {
                    list(&catalog, &aliases)
                }
            }
        }
    })
    .await
}

fn list(catalog: &PluginCommandCatalog, aliases: &Aliases<'_>) -> i32 {
    let mut out = io::stdout().lock();
    let result = (|| {
        if catalog.commands.is_empty() {
            return writeln!(out, "The selected Daemon has no active plugin commands.");
        }
        let mut listed = HashSet::new();
        for (verb, alias) in aliases {
            match alias {
                Alias::Flat(entry) => {
                    writeln!(out, "aoe {verb}\t{} {}", entry.plugin_id, entry.id)?;
                    listed.insert((&entry.plugin_id, &entry.id));
                }
                Alias::Group { leaves, .. } => {
                    for (leaf, entry) in leaves {
                        writeln!(out, "aoe {verb} {leaf}\t{} {}", entry.plugin_id, entry.id)?;
                        listed.insert((&entry.plugin_id, &entry.id));
                    }
                }
            }
        }
        let mut any_cli = !listed.is_empty();
        for entry in &catalog.commands {
            if entry.cli.as_ref().is_some_and(|cli| cli.supports_v1())
                && !listed.contains(&(&entry.plugin_id, &entry.id))
            {
                any_cli = true;
                writeln!(out, "aoe plugin run {} {}", entry.plugin_id, entry.id)?;
            }
        }
        if !any_cli {
            writeln!(
                out,
                "The selected Daemon does not advertise any supported CLI plugin commands."
            )?;
        }
        out.flush()
    })();
    if result.is_ok() {
        0
    } else {
        failure("Could not write the plugin command list.", false)
    }
}

#[derive(Debug, thiserror::Error)]
enum CatalogError {
    #[error("the five-second discovery deadline expired")]
    Timeout,
    #[error("AOE_DAEMON_URL is not valid UTF-8")]
    InvalidEndpoint,
    #[error("could not resolve the local Daemon socket")]
    LocalLookup,
    #[error("{0}")]
    Local(#[from] DiscoveryError),
    #[error("{0}")]
    Startup(#[from] ManagerError),
    #[error("{0}")]
    Auth(#[from] HttpError),
    #[error("{0}")]
    Client(&'static str),
}

async fn select_endpoint(url: Option<&str>) -> Result<DaemonEndpoint, CatalogError> {
    if let Some(url) = url {
        return Ok(remote_endpoint(url));
    }
    match std::env::var("AOE_DAEMON_URL") {
        Ok(value) if !value.trim().is_empty() => return Ok(remote_endpoint(&value)),
        Err(std::env::VarError::NotUnicode(_)) => return Err(CatalogError::InvalidEndpoint),
        _ => {}
    }
    Ok(tokio::task::spawn_blocking(discover_local)
        .await
        .map_err(|_| CatalogError::LocalLookup)??)
}

async fn catalog(
    url: Option<&str>,
    allow_start: bool,
) -> Result<(DaemonClient, PluginCommandCatalog), CatalogError> {
    let mut deadline = Instant::now() + DISCOVERY_BUDGET;
    let endpoint = match timeout_at(deadline, select_endpoint(url))
        .await
        .map_err(|_| CatalogError::Timeout)?
    {
        #[cfg(unix)]
        Err(CatalogError::Local(DiscoveryError::NoLocalDaemon)) if allow_start => {
            let endpoint = super::daemon_start::require_local_read_daemon().await?;
            deadline = Instant::now() + DISCOVERY_BUDGET;
            endpoint
        }
        result => result?,
    };
    let (auth, client, catalog) = timeout_at(deadline, async move {
        let auth = HttpClient::new(endpoint)?;
        let client = auth.single_attempt_daemon_client().await?;
        let catalog = client.plugin_command_catalog().await;
        Ok::<_, CatalogError>((auth, client, catalog))
    })
    .await
    .map_err(|_| CatalogError::Timeout)??;
    if matches!(
        &catalog,
        Err(DaemonClientError::Status {
            status: StatusCode::UNAUTHORIZED,
            ..
        })
    ) {
        auth.forget_passphrase_session().await;
    }
    let catalog = catalog.map_err(|error| match error {
        DaemonClientError::Status {
            status: StatusCode::NOT_FOUND,
            code: None,
            ..
        } => CatalogError::Client(
            "this Daemon does not provide a plugin command catalog; upgrade the Daemon",
        ),
        DaemonClientError::Timeout => CatalogError::Timeout,
        other => CatalogError::Client(client_error(&other).0),
    })?;
    Ok((client, catalog))
}

async fn invoke(
    client: &DaemonClient,
    entry: &PluginCommandEntry,
    session_id: Option<String>,
    argv: Vec<String>,
    submitted: &Cell<bool>,
) -> i32 {
    let Some(cli) = entry.cli.as_ref().filter(|cli| cli.supports_v1()) else {
        return failure(
            "The selected Daemon does not advertise CLI invocation for this command.",
            false,
        );
    };
    match (cli.context, session_id.is_some()) {
        (PluginCliContext::Session, false) => {
            return failure("This command needs --session <id> before --.", false)
        }
        (PluginCliContext::Daemon, true) => {
            return failure("This command does not accept --session.", false)
        }
        _ => {}
    }
    if !plugin_cli_argv_fits(&argv) {
        return failure("Use at most 128 arguments totaling 16 KiB.", false);
    }
    let request = PluginCliRequest {
        cli: PluginCliInvocation {
            version: PLUGIN_CLI_VERSION,
            plugin_id: entry.plugin_id.clone(),
            command_id: entry.id.clone(),
            argv,
            session_id,
        },
    };
    submitted.set(true);
    match client.invoke_plugin_cli(&request).await {
        Ok(result) if result.valid() => {
            submitted.set(false);
            match tokio::task::spawn_blocking(move || {
                let mut out = io::stdout().lock();
                let stdout = out
                    .write_all(result.stdout.as_bytes())
                    .and_then(|()| out.flush());
                drop(out);
                let mut err = io::stderr().lock();
                let stderr = err
                    .write_all(result.stderr.as_bytes())
                    .and_then(|()| err.flush());
                stdout.and(stderr).map(|()| result.exit_code)
            })
            .await
            {
                Ok(Ok(code)) => code,
                _ => failure(
                    "The command finished, but its output could not be written.",
                    false,
                ),
            }
        }
        Ok(_) => failure("The plugin returned an invalid command result.", true),
        Err(error) => {
            let (message, unknown) = client_error(&error);
            failure(message, unknown)
        }
    }
}

fn client_error(error: &DaemonClientError) -> (&'static str, bool) {
    use ApiErrorCode as Code;
    use DaemonClientError as Error;
    match error {
        Error::Status {
            status: StatusCode::UNAUTHORIZED,
            ..
        } => (
            "The Daemon refused authentication; check your credentials.",
            false,
        ),
        Error::Status {
            code: Some(code), ..
        } => match code {
            Code::ReadOnly => ("The selected Daemon is read-only.", false),
            Code::CityhallMode => ("CityHall mode does not allow CLI plugin commands.", false),
            Code::AccessPolicyDenied => (
                "The selected Daemon's access policy refused the request.",
                false,
            ),
            Code::PluginCliUnsupported => (
                "This Daemon or plugin worker does not support CLI invocation for this command.",
                false,
            ),
            Code::UnknownCommand => (
                "The plugin command is inactive or changed; check the selected Daemon's catalog.",
                false,
            ),
            Code::UnknownSession => ("That Session does not exist on the selected Daemon.", false),
            Code::PluginCliContext => (
                "The Session supplied does not match the command's context.",
                false,
            ),
            Code::PluginCliArguments => ("Use at most 128 arguments totaling 16 KiB.", false),
            Code::NoWorker | Code::NoHost => (
                "The plugin worker is not available on the selected Daemon.",
                false,
            ),
            Code::PluginCliReply => ("The plugin returned an invalid command result.", true),
            Code::PluginCliTimeout => ("The plugin command timed out.", true),
            Code::PluginCliAdmissionTimeout => {
                ("The Daemon timed out before sending the command.", false)
            }
            Code::PluginCliWorkerGone => ("The plugin worker stopped before answering.", true),
            _ => ("The selected Daemon refused the request.", true),
        },
        Error::Status {
            status: StatusCode::FORBIDDEN,
            ..
        } => ("The selected Daemon's policy refused the request.", false),
        Error::Status {
            status:
                StatusCode::NOT_FOUND
                | StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::UNPROCESSABLE_ENTITY,
            ..
        } => (
            "The selected Daemon does not support this CLI request.",
            false,
        ),
        Error::Status {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            ..
        } => ("The selected Daemon refused the request size.", false),
        Error::InvalidBaseUrl { .. } | Error::InvalidPathSegment => {
            ("The Daemon endpoint or command path is invalid.", false)
        }
        Error::InsecureCredentialTransport => (
            "Daemons outside loopback need HTTPS for credentials.",
            false,
        ),
        Error::Status { status, .. } if status.is_client_error() => {
            ("The selected Daemon refused the request.", false)
        }
        Error::Timeout => (
            "The selected Daemon did not answer before the deadline.",
            true,
        ),
        Error::AuthenticatedDecode | Error::Decode(_) | Error::ResponseTooLarge { .. } => {
            ("The selected Daemon returned an invalid response.", true)
        }
        _ => (
            "Could not complete the request to the selected Daemon.",
            true,
        ),
    }
}

fn failure(message: &str, unknown: bool) -> i32 {
    if unknown {
        super::output::diagnostic(format_args!("{message} {UNKNOWN}"));
    } else {
        super::output::diagnostic(format_args!("{message}"));
    }
    FAILED
}

pub fn run_cli(operation: impl Future<Output = i32>) -> i32 {
    let Ok(runtime) = tokio::runtime::Runtime::new() else {
        return failure("Could not start the plugin CLI.", false);
    };
    let code = runtime.block_on(operation);
    runtime.shutdown_background();
    code
}

async fn interruptible(submitted: &Cell<bool>, operation: impl Future<Output = i32>) -> i32 {
    tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            if signal.is_err() {
                return failure("Could not watch for interruption.", submitted.get());
            }
            if submitted.get() {
                super::output::diagnostic(format_args!("Stopped waiting. {UNKNOWN}"));
            }
            INTERRUPTED
        }
        result = operation => result,
    }
}
