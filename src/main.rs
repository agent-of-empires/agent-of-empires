//! Agent of Empires: terminal session manager for AI coding agents.

use agent_of_empires::cli::{self, Cli, Commands};
use agent_of_empires::logging::{self, LogConfig, ProcessContext, SubscriberTarget};
use agent_of_empires::migrations;
use agent_of_empires::tui;
use anyhow::Result;
use clap::{CommandFactory, Parser};
use clap_complete::generate;
use std::io::{IsTerminal, Write};

fn is_serve_command(cli: &Cli) -> bool {
    matches!(cli.command, Some(Commands::Serve(_)))
}

/// Seed CityHall before constructing the runtime.
fn seed_cityhall_env(cli: &Cli) {
    if let Some(Commands::Serve(args)) = &cli.command {
        if args.cityhall {
            // SAFETY: main calls this before any runtime or background work starts.
            unsafe {
                std::env::set_var("AOE_CITYHALL_MODE", "1");
            }
        }
    }
}

/// Hot-path, app-data-free and log-reading commands never open the log file
/// on their own; `AOE_LOG_LEVEL` still can.
fn skips_cli_sink(cli: &Cli) -> bool {
    matches!(
        cli.command,
        Some(Commands::Init(_))
            | Some(Commands::ExtractSessionId(_))
            | Some(Commands::Tmux { .. })
            | Some(Commands::Logs(_))
            | Some(Commands::Worktree {
                command: cli::worktree::WorktreeCommands::Cleanup {
                    sessions_only: true,
                    ..
                },
            })
            | Some(Commands::Acp {
                command: cli::acp::AcpCommands::Stop { all: false, .. },
            })
    )
}

/// The child's stdio is redirected to the log file, so tracing writes there too.
fn is_serve_daemon_child(cli: &Cli) -> bool {
    matches!(cli.command, Some(Commands::Serve(ref args)) if args.daemon_child)
}

/// Reject disabled Web starts while keeping lifecycle controls available.
fn serve_unavailable_error(cli: &Cli) -> Option<clap::Error> {
    cli::serve::serve_start_blocked(cli).then(|| {
        Cli::command().error(
            clap::error::ErrorKind::InvalidSubcommand,
            "unrecognized subcommand 'serve'",
        )
    })
}

fn main() -> Result<()> {
    agent_of_empires::process::prepare_to_fork();
    agent_of_empires::build_info::build_version();
    agent_of_empires::register_builtins();
    let argv: Vec<_> = std::env::args_os().collect();
    let helper = argv.get(1).and_then(|value| value.to_str());
    if helper == Some("__frozen-env") {
        return agent_of_empires::process::exec_frozen_environment();
    }
    if helper == Some("__opencode-yolo") {
        return agent_of_empires::process::exec_post_login_opencode_yolo();
    }
    if helper == Some(cli::serve::APPLY_SERVE_SETTINGS_HELPER) {
        return tokio::runtime::Runtime::new()?.block_on(cli::serve::finish_serve_settings());
    }
    if helper == Some("__vt-pipe") {
        let sock = argv
            .get(2)
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        return agent_of_empires::tui::run_vt_pipe(sock).map_err(Into::into);
    }

    let mut cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(error) => std::process::exit(cli::graft::handle_parse_error(&argv, error)),
    };
    if let Some(Commands::Completion { shell }) = cli.command {
        generate(shell, &mut Cli::command(), "aoe", &mut std::io::stdout());
        return Ok(());
    }
    if let Some(Commands::Plugin {
        command: cli::plugin::PluginCommands::Cli(command),
    }) = cli.command
    {
        let code = cli::graft::run_cli(cli::graft::run_explicit(
            command,
            cli.daemon_url.as_deref(),
            cli.no_autostart,
        ));
        std::process::exit(code);
    }

    cli.command = cli.command.map(Commands::resolve_daemon_alias);
    // Answered before logging setup so the probe's stdout is always one JSON document.
    if let Some(Commands::Serve(args)) = &cli.command {
        if args.lifecycle_capabilities {
            return cli::serve::print_lifecycle_capabilities();
        }
    }
    if let Some(Commands::PrimeRunner(args)) = cli.command {
        return tokio::runtime::Runtime::new()?
            .block_on(agent_of_empires::process::prime::run(args));
    }
    let read_source = cli::runtime_read::read_request_source(&cli);
    if let Some(err) = serve_unavailable_error(&cli) {
        err.exit();
    }
    if let Some(url) = &cli.daemon_url {
        // SAFETY: no runtime or background work has started.
        unsafe { agent_of_empires::acp::client::discovery::export_daemon_url(url) };
    }
    agent_of_empires::cli::daemon_start::set_autostart_disabled(cli.no_autostart);
    if let Some(Commands::Serve(args)) = &mut cli.command {
        // SAFETY: no runtime or background work has started.
        unsafe { args.take_env_secrets() }?;
    }
    seed_cityhall_env(&cli);
    tokio::runtime::Runtime::new()?.block_on(run_cli(cli, read_source))
}

async fn run_cli(mut cli: Cli, read_source: cli::runtime_read::ReadRequestSource) -> Result<()> {
    if cli.profile.is_none() {
        if let Some(profile) = read_source.env_profile.as_deref() {
            match profile.to_str() {
                Some(profile) => cli.profile = Some(profile.to_string()),
                None => Cli::command()
                    .error(
                        clap::error::ErrorKind::InvalidValue,
                        "AGENT_OF_EMPIRES_PROFILE must be valid UTF-8",
                    )
                    .exit(),
            }
        }
    }

    // Before anything calls `get_app_dir()`, which would create the dev dir.
    let debug_namespace_drift = agent_of_empires::session::debug_namespace_drift();

    let mut debug_log_warning: Option<String> = None;
    let env_cfg = LogConfig::from_env();
    let env_filter = env_cfg.filter_string();
    let is_serve = is_serve_command(&cli);
    let is_daemon_child = is_serve_daemon_child(&cli);
    let is_tui = cli.command.is_none();

    let ctx = if is_daemon_child {
        ProcessContext::ServeDaemonChild
    } else if is_serve {
        ProcessContext::ServeForeground
    } else if is_tui {
        ProcessContext::Tui
    } else {
        ProcessContext::OneShotCli
    };

    // `__acp-runner` lives as long as its session.
    let is_one_shot =
        ctx == ProcessContext::OneShotCli && !matches!(cli.command, Some(Commands::AcpRunner(_)));

    // `should_init` also decides which config warnings stay on stderr (see `run`).
    let should_init = matches!(
        ctx,
        ProcessContext::Tui | ProcessContext::ServeForeground | ProcessContext::ServeDaemonChild
    ) || env_filter.is_some();
    // One-shot commands log to the file too, but never create the app dir
    // (`aoe completion`, `aoe init` on read-only installs).
    let init_sink = should_init
        || (ctx == ProcessContext::OneShotCli
            && !skips_cli_sink(&cli)
            && agent_of_empires::session::app_dir_exists());

    let (init, log_path_for_msg) = if init_sink {
        let mut filter = env_filter
            .clone()
            .or_else(logging::load_persisted_filter)
            .unwrap_or_else(logging::serve_default_filter);
        if is_one_shot && env_filter.is_none() {
            filter.push_str(logging::HIDE_START_LINES);
        }

        match agent_of_empires::session::get_app_dir() {
            Ok(app_dir) => {
                let loaded_config = match agent_of_empires::session::load_config() {
                    Ok(opt) => opt,
                    Err(e) => {
                        eprintln!("warning: could not load config, using built-in defaults: {e}");
                        None
                    }
                };
                let log_cfg = loaded_config
                    .as_ref()
                    .map(|c| c.logging.clone())
                    .unwrap_or_default();
                let resolution = logging::resolve_sink(&log_cfg, &app_dir, ctx);
                let path_for_msg = match &resolution.target {
                    SubscriberTarget::File(p, _) => Some(p.clone()),
                    SubscriberTarget::Stdout => None,
                };
                let session_tee = if matches!(
                    ctx,
                    ProcessContext::ServeForeground | ProcessContext::ServeDaemonChild
                ) {
                    Some(agent_of_empires::acp::session_tee::SessionTeeLayer::new())
                } else {
                    None
                };
                let res = logging::init_subscriber_with_options(
                    resolution.target,
                    filter,
                    log_cfg.show_spans,
                    session_tee,
                    ctx != ProcessContext::OneShotCli,
                );
                if res.controller.is_some() && !is_one_shot {
                    logging::log_started();
                }
                if let Some(w) = resolution.warning {
                    tracing::warn!(target: "log.runtime", "{}", w);
                }
                (res, path_for_msg)
            }
            Err(_) => (
                logging::InitResult {
                    controller: None,
                    warning: if env_filter.is_some() {
                        Some(
                            "Log level requested but app dir unavailable; file logging disabled."
                                .to_string(),
                        )
                    } else {
                        None
                    },
                },
                None,
            ),
        }
    } else {
        (
            logging::InitResult {
                controller: None,
                warning: None,
            },
            None,
        )
    };

    if let Some(c) = init.controller.clone() {
        logging::install_controller(c);
    }
    if let Some(msg) = init.warning {
        debug_log_warning = Some(msg);
    }
    if let (Some(_), Some(path), Some(lvl)) = (
        init.controller.as_ref(),
        log_path_for_msg.as_ref(),
        env_cfg.level,
    ) {
        tracing::info!(target: "log.runtime", "Debug logging at {} to {}", lvl.as_str(), path.display());
    }

    // `{e:#}` keeps the cause chain on one line for the line-oriented sink. The detached
    // daemon child skips `eprintln!` because its stderr already goes to the log.
    let exit = match run(
        cli,
        is_daemon_child,
        should_init,
        debug_namespace_drift,
        debug_log_warning,
        read_source,
    )
    .await
    {
        Ok(exit) => exit,
        Err(e) => {
            if let Some(cli::Exit(code)) = e.downcast_ref::<cli::Exit>() {
                std::process::exit(*code);
            }
            tracing::error!(target: "log.runtime", "fatal: {e:#}");
            if !is_daemon_child {
                eprintln!("Error: {e:#}");
            }
            std::process::exit(1);
        }
    };
    // The one exit a served read takes, once the preflight has run. Every
    // other command exits from inside its own handler.
    if exit != 0 {
        std::process::exit(exit);
    }

    Ok(())
}

/// Print a served read's answer and name the exit code to leave with. Writing
/// the streams before returning is what lets `run` finish the shared
/// post-command steps first, so the daemon's bytes and the CLI's own warnings
/// reach the user in the order they are read.
fn emit_read_outcome(outcome: cli::runtime_read::ReadOutcome) -> i32 {
    if let Some(stdout) = outcome.stdout {
        if std::io::stdout()
            .lock()
            .write_all(stdout.as_bytes())
            .and_then(|()| std::io::stdout().lock().flush())
            .is_err()
        {
            eprint!(
                "{}",
                cli::runtime_read::read_sentence(cli::runtime_read::RENDERER_INTERNAL)
            );
            return 1;
        }
    }
    if let Some(stderr) = outcome.stderr {
        // Diagnostics are best-effort: a closed stderr cannot report its own failure.
        _ = std::io::stderr().lock().write_all(stderr.as_bytes());
    }
    outcome.exit
}

/// Run preflight and dispatch, preserving the runtime read's exit status.
async fn run(
    mut cli: Cli,
    is_daemon_child: bool,
    should_init: bool,
    debug_namespace_drift: Option<(std::path::PathBuf, std::path::PathBuf)>,
    debug_log_warning: Option<String>,
    read_source: cli::runtime_read::ReadRequestSource,
) -> Result<i32> {
    if cli.command.is_some() {
        if let Some((release, dev)) = debug_namespace_drift.as_ref() {
            eprintln!(
                "\n{}\n",
                agent_of_empires::session::format_debug_namespace_warning(release, dev),
            );
        }
    }

    // Settings and MCP commands must resolve migrated configuration.
    let command_name = cli.command.as_ref().and_then(cli::command_name);
    if matches!(
        cli.command,
        Some(Commands::Settings { .. }) | Some(Commands::Mcp { .. })
    ) {
        run_startup_migrations(command_name, is_daemon_child, None).await?;
    }

    // Skipped for the detached daemon child so a background `aoe serve` counts once,
    // and for the Mac app's internal agent catalog request.
    if !is_daemon_child && cli::definition::records_cli_usage(cli.command.as_ref()) {
        if let Some(name) = command_name {
            agent_of_empires::telemetry::track_cli_command(name).await;
        }
    }

    // No app data or migrations needed; these work in read-only environments such as Nix builds.
    match cli.command {
        Some(Commands::Init(args)) => return exit_zero(cli::init::run(args).await),
        Some(Commands::ExtractSessionId(args)) => {
            return exit_zero(cli::extract_session_id::run(args).await)
        }
        Some(Commands::Tmux { command }) => {
            use cli::tmux::TmuxCommands;
            return exit_zero(match command {
                TmuxCommands::Status(args) => cli::tmux::run_status(args),
            });
        }
        Some(Commands::Agents(args)) => {
            return exit_zero(cli::agents::run(
                args,
                cli.profile.as_deref().unwrap_or_default(),
            ))
        }
        Some(Commands::Logs(args)) => return exit_zero(cli::logs::run(args).await),
        Some(Commands::LogLevel(args)) => return exit_zero(cli::log_level::run(args).await),
        Some(Commands::Sounds { command }) => return exit_zero(cli::sounds::run(command).await),
        Some(Commands::Theme { command }) => {
            use cli::theme::ThemeCommands;
            return exit_zero(match command {
                ThemeCommands::List => {
                    cli::theme::run_list();
                    Ok(())
                }
                ThemeCommands::Export { name, output } => {
                    cli::theme::run_export(&name, output.as_deref())
                }
                ThemeCommands::Dir => cli::theme::run_dir(),
            });
        }
        Some(Commands::Settings { command }) => {
            let profile = cli.profile.as_deref().unwrap_or_default();
            return exit_zero(cli::settings::run(profile, command));
        }
        Some(Commands::Mcp { command }) => {
            let profile = cli.profile.clone().unwrap_or_default();
            let explicit = read_source.explicit_profile.is_some();
            return exit_zero(cli::mcp::run(&profile, explicit, command).await);
        }
        // Reads need no app data; writes go through the Daemon, which needs migrated data.
        Some(Commands::Skill { command }) if !command.writes() => {
            return exit_zero(cli::skill::run(command).await)
        }
        Some(Commands::Service(args)) => {
            return exit_zero(
                cli::service::run(cli.profile.as_deref().unwrap_or_default(), args.command).await,
            )
        }
        Some(Commands::Pair(args)) => return exit_zero(cli::pair::run(args.command).await),
        Some(Commands::Uninstall(args)) => return exit_zero(cli::uninstall::run(args).await),
        Some(Commands::Update(args)) => return exit_zero(cli::update::run(args).await),
        Some(Commands::Migrate(args)) => return exit_zero(cli::migrate::run(&args).await),

        Some(Commands::Add(args)) => {
            let profile = cli.profile.as_deref().unwrap_or_default();
            return exit_zero(cli::add::run(profile, *args).await);
        }
        Some(Commands::Group {
            command: command @ cli::group::GroupCommands::Move(_),
        }) => {
            return exit_zero(
                cli::group::run(cli.profile.as_deref().unwrap_or_default(), command).await,
            );
        }
        Some(Commands::Worktree {
            command: command @ cli::worktree::WorktreeCommands::Cleanup { .. },
        }) => {
            return exit_zero(
                cli::worktree::run(cli.profile.as_deref().unwrap_or_default(), command).await,
            );
        }
        Some(Commands::Setup(args)) => return exit_zero(cli::setup::run(args).await),
        Some(Commands::Acp {
            command:
                command @ (cli::acp::AcpCommands::Kill { .. }
                | cli::acp::AcpCommands::Restart { .. }
                | cli::acp::AcpCommands::Stop { all: false, .. }),
        }) => {
            let profile = cli.profile.as_deref().unwrap_or_default();
            return exit_zero(cli::acp::run(profile, command).await);
        }
        Some(Commands::Session {
            command: command @ cli::session::SessionCommands::Attach(_),
        }) => {
            anyhow::ensure!(
                read_source.explicit_url.is_none(),
                "Terminal attach requires the local Daemon. Remove --daemon-url and try again."
            );
            return exit_zero(
                cli::session::run(cli.profile.as_deref().unwrap_or_default(), command).await,
            );
        }
        Some(Commands::Session {
            command:
                command @ (cli::session::SessionCommands::Pin(_)
                | cli::session::SessionCommands::Unpin(_)
                | cli::session::SessionCommands::SetBase(_)
                | cli::session::SessionCommands::AddProject(_)
                | cli::session::SessionCommands::Rename(_)
                | cli::session::SessionCommands::SetWorktreeName(_)
                | cli::session::SessionCommands::Start(_)
                | cli::session::SessionCommands::Stop(_)
                | cli::session::SessionCommands::Import(_)
                | cli::session::SessionCommands::SetSessionId(_)),
        }) => {
            return exit_zero(
                cli::session::run(cli.profile.as_deref().unwrap_or_default(), command).await,
            )
        }
        Some(Commands::Session {
            command:
                command @ cli::session::SessionCommands::Restart(cli::session::RestartArgs {
                    tool: None,
                    to_profile: None,
                    ..
                }),
        }) => {
            return exit_zero(
                cli::session::run(cli.profile.as_deref().unwrap_or_default(), command).await,
            )
        }
        Some(Commands::Stop { .. }) => return exit_zero(cli::killall::stop_trap()),
        // Before the startup lock and migrations: see `cli::serve::run_control`.
        Some(Commands::Serve(ref args)) => {
            if let Some(result) = cli::serve::run_control(args).await {
                return exit_zero(result);
            }
        }
        _ => {}
    }

    let profile_explicit = cli.profile.is_some();
    let profile = cli.profile.unwrap_or_default();

    let serve_lock = match &mut cli.command {
        Some(Commands::Serve(args)) => {
            args.take_cli_secrets()?;
            let startup = cli::serve::lock_for_startup(&profile, args, true).await?;
            if startup.is_none() {
                return Ok(0);
            }
            startup
        }
        _ => None,
    };

    if cli.command.is_some() {
        run_startup_migrations(command_name, is_daemon_child, serve_lock.as_ref()).await?;
        agent_of_empires::session::poller::configure_session_id_poller_max_threads(
            agent_of_empires::session::poller::configured_session_id_poller_max_threads(&profile),
        );
    }

    // Unknown keys are only reported here; parse failures only when no subscriber is up.
    // Hidden machine-spawned subcommands never print into a worker's redirected stderr.
    if command_name.is_some() {
        let warning = if should_init {
            agent_of_empires::session::collect_startup_ignored_key_warnings(&profile)
        } else {
            agent_of_empires::session::collect_startup_config_warnings(&profile)
        };
        if let Some(w) = warning {
            eprintln!("{w}");
        }
    }
    // Shared bootstrap requires the normal preflight migrations to finish first.
    if let Some(command) = cli::runtime_read::classify(cli.command.as_ref()) {
        let outcome = cli::runtime_read::run(command, &read_source).await;
        return Ok(emit_read_outcome(outcome));
    }

    let result = match cli.command {
        Some(Commands::Ps(args)) => cli::ps::run(&profile, profile_explicit, args).await,
        Some(Commands::Remove(args)) => cli::remove::run(&profile, args).await,
        Some(Commands::Send(args)) => cli::send::run(&profile, args).await,
        Some(Commands::Suggest(args)) => {
            cli::suggest::run(args, profile_explicit.then_some(profile.as_str())).await
        }
        Some(Commands::Killall(args)) => cli::killall::run(args).await,
        Some(Commands::Session { command }) => cli::session::run(&profile, command).await,
        Some(Commands::Group { command }) => cli::group::run(&profile, command).await,
        Some(Commands::Plugin { command }) => cli::plugin::run(command).await,
        Some(Commands::Profile { command }) => cli::profile::run(&profile, command).await,
        Some(Commands::Project { command }) => {
            cli::project::run(&profile, profile_explicit, command).await
        }
        Some(Commands::Worktree { command }) => cli::worktree::run(&profile, command).await,
        Some(Commands::Skill { command }) => cli::skill::run(command).await,
        Some(Commands::Cityhall { command }) => cli::cityhall::run(command).await,
        Some(Commands::Telemetry { command }) => {
            return exit_zero(cli::telemetry::run(command).await)
        }
        Some(Commands::Serve(args)) => cli::serve::run(&profile, args, serve_lock).await,
        Some(Commands::Url(args)) => cli::url::run(args),
        Some(Commands::Sandbox { command }) => cli::sandbox::run(&profile, command).await,
        // Runs after migrations, which run for every command: `approve` writes
        // state.toml, and on a pre-v021 install v021 strips [app_state] from
        // config.toml without copying it, dropping every other key.
        Some(Commands::Hooks { command }) => cli::hooks::run(&profile, command),
        Some(Commands::Acp { command }) => cli::acp::run(&profile, command).await,
        Some(Commands::AcpRunner(args)) => agent_of_empires::process::runner::run(*args).await,
        None => {
            let drift_msg = debug_namespace_drift.as_ref().map(|(release, dev)| {
                agent_of_empires::session::format_debug_namespace_warning(release, dev)
            });
            let combined = match (debug_log_warning, drift_msg) {
                (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            tui::run(&profile, combined).await
        }
        _ => anyhow::bail!("internal error: runtime read reached local dispatch"),
    };
    exit_zero(result)
}

/// Advance the schema, or verify it where migrating is the parent's job.
///
/// `is_daemon_child` is the detached background `aoe serve` child: the parent
/// already ran the migrations and is holding the daemon lifecycle transaction
/// that this child is about to receive. A migration running here would race
/// the parent on `.schema_version` and, for the one that writes the launch
/// record, wait on the very lock the parent holds. Verify the schema instead
/// of migrating, and fail closed.
async fn run_startup_migrations(
    command_name: Option<&str>,
    is_daemon_child: bool,
    startup: Option<&cli::serve::ServeStartup>,
) -> Result<()> {
    if is_daemon_child {
        return migrations::assert_schema_current();
    }
    let reporter = command_name.is_some().then(cli::migrate::stderr_reporter);
    match startup {
        Some(startup) => startup.run_migrations(reporter),
        None => {
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            cli::migrate::run_offering_restart(reporter, interactive).await
        }
    }
}
/// Every command above exits from inside its own handler, so completing one
/// leaves the process with the ordinary success code.
fn exit_zero(result: Result<()>) -> Result<i32> {
    result.map(|()| 0)
}
