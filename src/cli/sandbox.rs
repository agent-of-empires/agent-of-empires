//! `aoe sandbox`: reclaim orphaned per-session agent stores and log the sandboxes in.

use std::future::Future;
use std::io::Write;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use clap::{Args, Subcommand};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio_util::sync::CancellationToken;

use crate::migrations::progress::format_bytes;
use crate::session::config::container_config::{
    declared_sandbox_layers, sandbox_login_status, SandboxLoginStatus,
};
use crate::session::config::SharedCredentialMode;
use crate::session::sandbox_login::code::LoginCode;
use crate::session::sandbox_login::helper::{LoginError, LoginHelper};
use crate::session::sandbox_store_reclaim as reclaim;

#[derive(Subcommand)]
pub enum SandboxCommands {
    /// Report per-session agent stores whose session no longer exists in any
    /// profile, and how much disk they hold. Reports only unless `--delete`
    /// is given: a store can hold a copy of that agent's credentials.
    Reclaim(ReclaimArgs),
    /// Log an agent's sandboxes in (sandbox.shared_credential = "separate_login"):
    /// prints a sign-in link, then reads the code shown after sign-in. The login
    /// belongs to one shared credential file per profile and tool: an agent with its
    /// own `session.agent_config_dir` entry (a wrapper agent) has
    /// its own file, so a session of profile X running tool T waiting for the login
    /// needs `aoe sandbox login -p X --tool T`. The file follows the command T
    /// launches (`agent_command_override`, else `custom_agents`, else the built-in).
    /// Only agents that declare a sandbox login have one; today that is Claude.
    Login(LoginArgs),
    /// Show what plugins add to the sandbox image: the plugin, the build steps, the
    /// image tag and whether it is built. Pulls and builds nothing.
    Doctor,
}

#[derive(Args)]
pub struct ReclaimArgs {
    /// Remove the reported stores instead of only naming them.
    #[arg(long)]
    pub delete: bool,
}

#[derive(Args)]
pub struct LoginArgs {
    /// The agent whose sandboxes the login is for: the tool name of the sessions
    /// waiting for it. Defaults to the profile's default tool when it has a sandbox
    /// login, else the only agent that has one.
    #[arg(long)]
    pub tool: Option<String>,
    /// The command the launch runs for `--tool` when a session overrides the profile's:
    /// the login lands in the file that launch is gated on. A session that waits for the
    /// login names it in the message it stops with; without `--command` the profile's
    /// command for the tool is used.
    #[arg(long, requires = "tool", value_name = "COMMAND")]
    pub command: Option<String>,
    /// Only report whether the shared credential file needs a login:
    /// exit 0 when ok, 2 when needed, 3 when not applicable (`host_seed` mode, a
    /// tool without a shared credential file, or a login that is needed on Apple
    /// Container, which cannot run the login helper).
    #[arg(long, conflicts_with = "force")]
    pub check: bool,
    /// Log in again even though the shared credential is usable.
    #[arg(long)]
    pub force: bool,
}

pub async fn run(profile: &str, command: SandboxCommands) -> Result<()> {
    match command {
        SandboxCommands::Reclaim(args) => run_reclaim(args),
        SandboxCommands::Login(args) => run_sandbox_login(profile, args).await,
        SandboxCommands::Doctor => {
            // Its runtime commands have their own process group, which Ctrl-C does not reach.
            let cancel = CancellationToken::new();
            let doctor = tokio::task::spawn_blocking({
                let (profile, cancel) = (profile.to_owned(), cancel.clone());
                move || run_doctor(&profile, &cancel)
            });
            let interrupt = cancel.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    interrupt.cancel();
                }
            });
            doctor.await?;
            if cancel.is_cancelled() {
                return Err(super::Exit(130).into());
            }
            Ok(())
        }
    }
}

fn run_doctor(profile: &str, cancel: &CancellationToken) {
    use crate::containers::{derived_image::LayeredImageStatus, error::DockerError};

    let config = crate::session::config::profile_config::resolve_config_or_warn(profile);
    let runtime = crate::containers::get_container_runtime();
    let image = config.sandbox.effective_image();
    let automatic = config.sandbox.picks_automatic_image(&image);
    let base = match runtime.local_image(&image, automatic, cancel) {
        Ok(base) => {
            println!("Base image: {base}");
            base
        }
        Err(error) => {
            println!("Base image: {image} (unknown whether it is on this host: {error})");
            image
        }
    };
    let registry = crate::plugin::registry();
    let mut declared = false;
    for plugin in registry.active() {
        for entry in &plugin.manifest.agent_integrations {
            let layers = &entry.sandbox_layers;
            if layers.is_empty() {
                continue;
            }
            declared = true;
            println!("\n{} (plugin {})", entry.tool, plugin.id());
            for line in layers
                .iter()
                .flat_map(crate::plugin::agent_integration::sandbox_layer_lines)
            {
                println!("{line}");
            }
            let used = declared_sandbox_layers(&entry.tool, None, &config.session) == *layers;
            let status = if !used {
                "not used: another agent or command provides this tool".to_string()
            } else {
                match runtime.layered_image_status(&base, layers, cancel) {
                    Ok(LayeredImageStatus::Built(tag)) => format!("{tag} (built)"),
                    Ok(LayeredImageStatus::Missing(tag)) => {
                        format!("{tag} (built on the next sandbox start)")
                    }
                    Ok(LayeredImageStatus::Refused(reason)) => {
                        format!("not built: {reason}, sandboxes use the base image")
                    }
                    Err(DockerError::Cancelled(_)) => return,
                    Err(DockerError::ImageNotFound(_)) => {
                        "not built: the base image is not on this host yet".into()
                    }
                    Err(error) => format!("unknown: {error}"),
                }
            };
            println!("  image: {status}");
        }
    }
    if !declared {
        println!("No active plugin adds to the sandbox image.");
    }
}

#[tracing::instrument(target = "cli.sandbox", skip_all, fields(profile = %profile))]
async fn run_sandbox_login(profile: &str, args: LoginArgs) -> Result<()> {
    let tool = resolve_tool(profile, args.tool)?;
    if args.check {
        let (owned, tool, command) = (profile.to_string(), tool, args.command);
        let (line, code) =
            tokio::task::spawn_blocking(move || check_login(&owned, &tool, command.as_deref()))
                .await?;
        println!("{line}");
        return match code {
            0 => Ok(()),
            code => Err(super::Exit(code).into()),
        };
    }

    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending().await
        }
    };
    tokio::pin!(interrupt);
    eprintln!("Starting the {tool} login helper…");
    let helper = start_login(
        profile,
        &tool,
        args.command.as_deref(),
        args.force,
        interrupt.as_mut(),
    )
    .await
    .map_err(login_failure)?;
    println!("Open this link and sign in:\n\n  {}\n", helper.url());
    let outcome = tokio::select! {
        outcome = read_and_submit(
            &*helper,
            tokio::io::BufReader::new(tokio::io::stdin()),
            std::io::stderr(),
        ) => outcome,
        () = interrupt => {
            eprintln!("\ncancelling…");
            Err(LoginError::Cancelled)
        }
    };
    if let Err(error) = outcome {
        helper.cancel().await;
        return Err(login_failure(error));
    }
    println!("Logged in. The {tool} sandboxes use the new login from their next start.");
    Ok(())
}

/// Starts the login helper. Once `interrupt` resolves, cancels the start and returns when the
/// commands it ran are gone: an image build has its own process group, which Ctrl-C does not reach.
async fn start_login(
    profile: &str,
    tool: &str,
    command: Option<&str>,
    force: bool,
    interrupt: impl Future<Output = ()>,
) -> Result<Arc<LoginHelper>, LoginError> {
    let cancel = CancellationToken::new();
    let spawned = OnceLock::new();
    let admit = |spawn: &mut dyn FnMut() -> Result<Arc<LoginHelper>, LoginError>| -> Result<_, _> {
        let helper = spawn()?;
        _ = spawned.set(Arc::clone(&helper));
        Ok(helper)
    };
    let start = LoginHelper::start_admitted(profile, tool, command, force, &cancel, &admit);
    tokio::pin!(start);
    tokio::select! {
        // The signal handler is installed before the preparation starts.
        biased;
        () = interrupt => {}
        started = &mut start => return started,
    }
    eprintln!("\ncancelling…");
    cancel.cancel();
    match spawned.get() {
        // The preparation is over, and the wait for the link does not read the token.
        Some(helper) => {
            helper.cancel().await;
        }
        None => {
            _ = start.await;
        }
    }
    Err(LoginError::Cancelled)
}

/// The tool a login is for: `--tool`, else the profile's default tool when it has a sandbox
/// login, else the only agent that has one.
fn resolve_tool(profile: &str, tool: Option<String>) -> Result<String> {
    if let Some(tool) = tool {
        return Ok(tool);
    }
    crate::session::config::container_config::default_login_tool(profile).ok_or_else(|| {
        anyhow::anyhow!(
            "no default agent has a sandbox login: pass --tool (agents with one: {})",
            crate::session::config::container_config::login_capable_agents()
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// The `--check` line and exit status for `tool` under `profile`.
fn check_login(profile: &str, tool: &str, command: Option<&str>) -> (String, i32) {
    let mode = crate::session::config::profile_config::resolve_config_or_warn(profile)
        .sandbox
        .shared_credential;
    check_report(sandbox_login_status(profile, tool, command), mode, tool)
}

/// The `--check` line and exit status for `status`. `NotApplicable` has two causes
/// that `mode` and `tool` tell apart.
fn check_report(
    status: SandboxLoginStatus,
    mode: SharedCredentialMode,
    tool: &str,
) -> (String, i32) {
    match status {
        SandboxLoginStatus::Ok { refresh_expires_at } => {
            let expiry = refresh_expires_at
                .and_then(|ms| i64::try_from(ms).ok())
                .and_then(crate::time::Timestamp::from_millis)
                .map(|at| {
                    format!(
                        " (refresh token expires {})",
                        at.to_rfc3339_opts(crate::time::SecondsFormat::Secs, true)
                    )
                })
                .unwrap_or_default();
            (format!("sandbox login for {tool}: ok{expiry}"), 0)
        }
        SandboxLoginStatus::Needed => (format!("sandbox login for {tool}: needed"), 2),
        SandboxLoginStatus::Unsupported => (
            format!(
                "sandbox login for {tool}: not applicable ({})",
                crate::session::SandboxLoginUnsupported
            ),
            3,
        ),
        SandboxLoginStatus::NotApplicable if mode == SharedCredentialMode::SeparateLogin => (
            format!(
                "sandbox login for {tool}: not applicable ({tool} is unknown or declares no sandbox login)"
            ),
            3,
        ),
        SandboxLoginStatus::NotApplicable => (
            format!(
                "sandbox login for {tool}: not applicable (sandbox.shared_credential is \"host_seed\")"
            ),
            3,
        ),
    }
}

/// Where a login code goes; `LoginHelper` in production.
pub(crate) trait CodeSink {
    /// One code per login: any `Err` ends it.
    async fn submit_code(&self, code: LoginCode) -> Result<(), LoginError>;
    /// Resolves once the login ended without a code (timeout, cancel, client exit).
    async fn ended(&self) -> LoginError;
}

/// Prompts on `err` until a line parses as a code, then submits that one code.
/// EOF on `input` gives `Cancelled` without a submission.
async fn read_and_submit<R: AsyncBufRead + Unpin, W: Write>(
    sink: &impl CodeSink,
    mut input: R,
    mut err: W,
) -> Result<(), LoginError> {
    loop {
        write!(err, "Paste the code: ")
            .and_then(|()| err.flush())
            .map_err(|e| LoginError::Other(e.into()))?;
        let mut line = String::new();
        let read = tokio::select! {
            read = input.read_line(&mut line) => read,
            ended = sink.ended() => return Err(ended),
        };
        match read {
            Ok(0) => return Err(LoginError::Cancelled),
            Ok(_) => {}
            Err(e) => return Err(LoginError::Other(e.into())),
        }
        match LoginCode::parse(line) {
            Ok(code) => return sink.submit_code(code).await,
            Err(invalid) => {
                writeln!(err, "{invalid}").map_err(|e| LoginError::Other(e.into()))?;
            }
        }
    }
}

/// The error the command ends with; a rejected code needs a new link.
fn login_failure(error: LoginError) -> anyhow::Error {
    match error {
        LoginError::Failed { .. } => {
            anyhow::anyhow!("{error}\nRun aoe sandbox login again for a new link.")
        }
        error => error.into(),
    }
}

impl CodeSink for LoginHelper {
    async fn submit_code(&self, code: LoginCode) -> Result<(), LoginError> {
        LoginHelper::submit_code(self, code).await
    }

    async fn ended(&self) -> LoginError {
        LoginHelper::ended(self).await
    }
}

fn run_reclaim(args: ReclaimArgs) -> Result<()> {
    if !args.delete {
        let plan = reclaim::report()?;
        print_plan(&plan);
        if !plan.orphans.is_empty() {
            println!("\nRun `aoe sandbox reclaim --delete` to remove them.");
        }
        return Ok(());
    }

    let outcome = reclaim::reclaim()?;
    print_plan(&outcome.plan);
    println!();
    if outcome.removed.is_empty() {
        println!("Removed nothing.");
    } else {
        println!(
            "Removed {} store(s), freeing {}.",
            outcome.removed.len(),
            format_bytes(outcome.freed())
        );
    }
    for (path, reason) in &outcome.failures {
        eprintln!("aoe: kept {}: {reason}", path.display());
    }
    Ok(())
}

fn print_plan(plan: &reclaim::Plan) {
    println!(
        "Scanned {} store root(s) against {} session(s) across all profiles.",
        plan.roots.len(),
        plan.owners
    );
    for (path, reason) in &plan.preserved {
        println!("  preserved  {}  ({})", path.display(), reason.label());
    }
    if plan.orphans.is_empty() {
        println!("No orphaned agent stores.");
        return;
    }
    for orphan in &plan.orphans {
        println!(
            "  orphan     {}  ({})",
            orphan.path.display(),
            format_bytes(orphan.bytes)
        );
    }
    println!(
        "{} orphaned store(s), {} total.",
        plan.orphans.len(),
        format_bytes(plan.bytes())
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    const DEADLINE: Duration = Duration::from_secs(10);

    #[test]
    #[serial_test::serial]
    fn sandbox_login_cli_check_names_the_cause_of_not_applicable() {
        let _home = crate::session::test_support::isolate_app_dir();
        let profile = crate::session::config::effective_profile("");
        assert_eq!(
            check_login(&profile, "claude", None),
            (
                "sandbox login for claude: not applicable (sandbox.shared_credential is \"host_seed\")"
                    .to_string(),
                3
            )
        );

        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        for tool in ["claude-persnal", "codex"] {
            let (line, code) = check_login(&profile, tool, None);
            assert_eq!(code, 3, "{tool}");
            assert!(!line.contains("host_seed"), "{tool}: {line}");
            assert!(line.contains(tool), "{tool}: {line}");
            assert!(line.contains("declares no sandbox login"), "{tool}: {line}");
        }
        assert_eq!(
            check_login(&profile, "claude", None).1,
            2,
            "a real tool still needs the login"
        );

        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime =
                crate::session::config::ContainerRuntimeName::AppleContainer;
        })
        .unwrap();
        assert_eq!(
            check_login(&profile, "claude", None),
            (
                "sandbox login for claude: not applicable (sandbox.shared_credential is separate_login, which is not supported with Apple Container; use host_seed or Docker/Podman)"
                    .to_string(),
                3
            )
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_cli_interrupt_ends_the_image_preparation() {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::hanging_pull_container_runtime(home.path());
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
            c.sandbox.container_runtime = crate::session::config::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let profile = crate::session::config::effective_profile("");
        let pulling = async {
            while !std::fs::read_to_string(&calls)
                .unwrap_or_default()
                .contains("pull")
            {
                tokio::task::yield_now().await;
            }
        };
        let started = tokio::time::timeout(
            DEADLINE,
            start_login(&profile, "claude", None, true, pulling),
        )
        .await
        .expect("the interrupt ends the start well before the pull would");
        assert!(matches!(started.err(), Some(LoginError::Cancelled)));
    }

    /// Records submitted codes; answers with `answer` and ends with `ended` (never when `None`).
    struct FakeSink {
        submitted: Mutex<Vec<String>>,
        answer: fn() -> Result<(), LoginError>,
        ended: Option<fn() -> LoginError>,
    }

    impl FakeSink {
        fn new(answer: fn() -> Result<(), LoginError>) -> Self {
            Self {
                submitted: Mutex::new(Vec::new()),
                answer,
                ended: None,
            }
        }

        fn submitted(&self) -> Vec<String> {
            self.submitted.lock().unwrap().clone()
        }
    }

    impl CodeSink for FakeSink {
        async fn submit_code(&self, code: LoginCode) -> Result<(), LoginError> {
            self.submitted
                .lock()
                .unwrap()
                .push(code.as_str().to_string());
            (self.answer)()
        }

        async fn ended(&self) -> LoginError {
            match self.ended {
                Some(ended) => ended(),
                None => std::future::pending().await,
            }
        }
    }

    async fn read(sink: &FakeSink, input: &str) -> (Result<(), LoginError>, String) {
        let mut err = Vec::new();
        let result =
            tokio::time::timeout(DEADLINE, read_and_submit(sink, input.as_bytes(), &mut err))
                .await
                .expect("deadline exceeded");
        (result, String::from_utf8(err).unwrap())
    }

    #[tokio::test]
    async fn sandbox_login_cli_reads_one_code() {
        let sink = FakeSink::new(|| Ok(()));
        let (result, err) = read(&sink, "has space\ngood\n").await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(sink.submitted(), ["good"]);
        let invalid = crate::session::sandbox_login::code::CodeError::InvalidCharacter.to_string();
        assert_eq!(
            err,
            format!("Paste the code: {invalid}\nPaste the code: "),
            "the code itself is never written"
        );

        let sink = FakeSink::new(|| {
            Err(LoginError::Failed {
                message: "Login failed: Request failed with status code 400 (exit 1)".into(),
            })
        });
        let (result, _) = read(&sink, "wrong-AAAA\nsecond-BBBB\n").await;
        assert_eq!(sink.submitted(), ["wrong-AAAA"], "one code per helper");
        let failure = login_failure(result.unwrap_err()).to_string();
        assert_eq!(
            failure,
            "the sandbox login failed:\nLogin failed: Request failed with status code 400 (exit 1)\n\
             Run aoe sandbox login again for a new link."
        );
        assert_eq!(
            login_failure(LoginError::Timeout).to_string(),
            "the sandbox login timed out"
        );

        let sink = FakeSink::new(|| Ok(()));
        let (result, err) = read(&sink, "").await;
        assert!(matches!(result, Err(LoginError::Cancelled)), "{result:?}");
        assert!(sink.submitted().is_empty());
        assert_eq!(err, "Paste the code: ");

        // The login ending while the terminal stays silent ends the wait.
        let mut sink = FakeSink::new(|| Ok(()));
        sink.ended = Some(|| LoginError::Timeout);
        let (_input, idle) = tokio::io::duplex(64);
        let mut err = Vec::new();
        let result = tokio::time::timeout(
            DEADLINE,
            read_and_submit(&sink, tokio::io::BufReader::new(idle), &mut err),
        )
        .await
        .expect("deadline exceeded");
        assert!(matches!(result, Err(LoginError::Timeout)), "{result:?}");
        assert!(sink.submitted().is_empty());
    }
}
