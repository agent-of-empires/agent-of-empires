//! Building the shell command a session launches with.

use super::execution::{UnattestableContainer, UnattestedCodexPolicy, UnpinnedCodexLaunch};
use super::*;
use crate::session::capture::CodexRolloutScanLimit;

pub(super) struct LaunchCommandParts {
    command: Option<String>,
    is_existing: bool,
    omp_capture_plan: Option<OmpCapturePlan>,
    launch_env: LaunchEnvironment,
    fork_mints_child: bool,
    fork_child_capturable: bool,
    launch_id: String,
    sandbox_launch: Option<super::SandboxLaunch>,
    unresolved_launch: Option<super::UnresolvedLaunch>,
    launch_declaration: Option<super::LaunchDeclaration>,
}

#[derive(Default)]
pub(super) struct LaunchEnvironment {
    pub(super) pane: Vec<tmux::PaneEnvMutation>,
    pub(super) container: Vec<(String, String)>,
}

pub(super) struct PreparedLaunch {
    pub(super) command: Option<String>,
    pub(super) is_existing: bool,
    pub(super) omp_capture_plan: Option<OmpCapturePlan>,
    pub(super) fork_mints_child: bool,
    /// Whether a minted child can be captured; if not, the launch spends the fork.
    pub(super) fork_child_capturable: bool,
    pub(super) launch_env: LaunchEnvironment,
    pub(super) expected_conversation: ConversationState,
    pub(super) sandbox_context_reset: Option<(String, Vec<String>)>,
    pub(super) canonical_conversation: Option<ConversationState>,
    pub(super) expected_prior_omp_generation: Option<String>,
    pub(super) execution: Option<super::execution::NativeExecution>,
    pub(super) sandbox_launch: Option<super::SandboxLaunch>,
    pub(super) unresolved_launch: Option<super::UnresolvedLaunch>,
    /// The takeover declaration the launch branch taken runs, recorded on commit.
    pub(super) launch_declaration: Option<super::LaunchDeclaration>,
    /// Intentional replacement, relocation and store adoption require durable confirmation.
    pub(super) require_conversation_publication: bool,
}

type LaunchRouting = (
    Option<super::execution::NativeExecution>,
    Option<UnpinnedCodexLaunch>,
);

/// The one id a launch's environment and records share.
fn launch_id_of(execution: Option<&super::execution::NativeExecution>) -> String {
    execution.map_or_else(
        || uuid::Uuid::new_v4().to_string(),
        |execution| execution.inputs.launch_id.clone(),
    )
}

fn prepared_fork_mints_child(
    agent: Option<&crate::agents::AgentDef>,
    intent: &ResumeIntent,
    context: &super::execution::AgentLaunchContext<'_>,
) -> bool {
    matches!(intent, ResumeIntent::Fork { .. })
        && agent.is_some_and(|agent| {
            agent
                .fork_strategy
                .resolve(context.generation())
                .is_some_and(|strategy| strategy.mints_child())
        })
}

fn resolved_yolo<'a>(
    agent: &'a crate::agents::AgentDef<'a>,
    launch_context: &super::execution::AgentLaunchContext<'_>,
) -> Option<&'a crate::agents::YoloMode<'a>> {
    let yolo = agent.yolo.as_ref()?;
    let generation = launch_context.generation();
    match yolo.resolve(generation) {
        Some(resolved) => Some(resolved),
        None => {
            // Neither spelling can be claimed for a build whose help never
            // answered, and sending the wrong one is silently inert.
            tracing::warn!(target: "session.store", tool = agent.name,
                "agent --help did not answer, so its approval mechanism cannot be established; \
                 the launch runs without it");
            None
        }
    }
}

/// The shell construct in `command` that would take an argument AoE appends, so
/// the agent never receives it as argv.
///
/// Unlike `direct_launch_words`, which describes the output of executable
/// discovery, anything the shell resolves before running the agent is fine here:
/// a quoted path, `~`, `$HOME` or an escaped space all still name the agent. Only
/// an operator, comment or substitution moves the appended argument elsewhere.
fn shell_consumed_by(command: &str) -> Option<&'static str> {
    #[derive(PartialEq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut quote = Quote::None;
    // The shell only reads `#` as a comment where a word begins.
    let mut at_word_start = true;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match quote {
            Quote::Single => {
                if c == '\'' {
                    quote = Quote::None;
                }
            }
            Quote::Double => match c {
                '"' => quote = Quote::None,
                '\\' => drop(chars.next()),
                _ => {}
            },
            Quote::None => match c {
                '\'' => {
                    quote = Quote::Single;
                    at_word_start = false;
                }
                '"' => {
                    quote = Quote::Double;
                    at_word_start = false;
                }
                // A backslash-newline is removed before tokenization, so it
                // neither starts nor ends a word: `helper \<LF># x` is still a
                // comment, while `\#` is a literal `#` inside a word.
                '\\' => match chars.next() {
                    Some('\n') => {}
                    _ => at_word_start = false,
                },
                '|' => return Some("a pipe (`|`)"),
                '&' => return Some("a chained command (`&`)"),
                ';' => return Some("a second command (`;`)"),
                '<' | '>' => return Some("a redirection"),
                '#' if at_word_start => return Some("a comment (`#`)"),
                '(' | ')' => return Some("a subshell"),
                '`' => return Some("a command substitution"),
                '\n' | '\r' => return Some("a line break"),
                _ => at_word_start = c.is_whitespace(),
            },
        }
    }
    None
}

/// The text AoE appends a mode or instruction flag to, as the user or
/// declaration wrote it: the supplied command plus the session's extra args.
///
/// The flag lands after both, so both are scanned. AoE's own rendering (a quoted
/// program path, a quoted model value) is not part of it.
fn appended_flag_invocation(supplied: &str, extra_args: &str) -> String {
    if extra_args.is_empty() {
        supplied.to_owned()
    } else {
        format!("{supplied} {extra_args}")
    }
}

/// Refuse an argument AoE appends for the agent when the shell would consume it,
/// naming the construct so a declaration can be corrected.
fn refuse_shell_consumed_argument(command: &str, argument: &str) -> Result<()> {
    if let Some(construct) = shell_consumed_by(command) {
        anyhow::bail!(
            "`{}` contains {}, so the agent's {} would reach the shell instead of the agent; declare the bare agent invocation",
            command,
            construct,
            argument
        );
    }
    Ok(())
}

fn prime_runtime_for_capture(
    capture: Option<&CaptureContext>,
) -> Option<&crate::process::prime::PrimeRuntime> {
    match capture? {
        CaptureContext::Prime { runtime, .. } => runtime.as_ref(),
        CaptureContext::PrimeStatus(runtime) => Some(runtime),
        _ => None,
    }
}

fn wrap_prime_launch(
    command: &str,
    execution: Option<&super::execution::NativeExecution>,
    daemon_command: Option<&str>,
    rewind_container_env: bool,
) -> Result<String> {
    let Some(runtime) =
        execution.and_then(|execution| prime_runtime_for_capture(execution.capture.as_ref()))
    else {
        return Ok(command.to_owned());
    };
    let exe = std::env::current_exe()?;
    let encoded = serde_json::to_string(runtime)?;
    let daemon = daemon_command
        .map(|command| {
            format!(
                " --daemon-command {}",
                crate::session::environment::shell_escape_script_word(command)
            )
        })
        .unwrap_or_default();
    let rewind = if rewind_container_env {
        " --rewind-container-env"
    } else {
        ""
    };
    Ok(format!(
        "{} __prime-agent --runtime {}{}{rewind} -- sh -c {}",
        shell_escape(&exe.to_string_lossy()),
        shell_escape(&encoded),
        daemon,
        crate::session::environment::shell_escape_script_word(command)
    ))
}

/// Append yolo-mode flags or environment variables to a launch command.
///
/// `invocation` is the command as the user or declaration wrote it plus the
/// session's extra args, before AoE renders and pins it: the refusal is about
/// that text, never about the quoting AoE's own rendering adds for a path.
fn apply_yolo_mode(
    cmd: &mut String,
    yolo: &crate::agents::YoloMode,
    is_sandboxed: bool,
    invocation: &str,
) -> Result<()> {
    match yolo {
        crate::agents::YoloMode::CliFlag(flag) => {
            refuse_shell_consumed_argument(invocation, "mode flag")?;
            *cmd = format!("{} {}", cmd, flag);
        }
        crate::agents::YoloMode::EnvVar(key, value) if !is_sandboxed => {
            *cmd = format_env_var_prefix(key, value, cmd);
        }
        crate::agents::YoloMode::EnvVar(..)
        | crate::agents::YoloMode::AlwaysYolo
        | crate::agents::YoloMode::EitherGeneration { .. } => {}
    }
    Ok(())
}

/// Format an environment variable assignment as a shell-safe command prefix.
fn format_env_var_prefix(key: &str, value: &str, cmd: &str) -> String {
    let escaped = shell_escape(value);
    format!("{}={} {}", key, escaped, cmd)
}

/// Append the agent's session-name flag with the title typed in the New Session dialog, on the
/// first launch only and when `session.name_agent_session` is on.
fn apply_first_launch_agent_name(
    cmd: &mut String,
    agent: Option<&crate::agents::AgentDef>,
    inst: &Instance,
    execution: Option<&super::execution::NativeExecution>,
    resumes: bool,
) {
    // A resumed conversation may carry a name the user gave it inside the agent.
    let Some(agent) = agent.filter(|_| inst.first_launch_names_agent && !resumes) else {
        return;
    };
    let title = inst.title.trim();
    // A leading hyphen reads as another flag to the agent's parser, which rejects the launch.
    if title.is_empty() || title.starts_with('-') {
        return;
    }
    if !crate::session::config::profile_config::resolve_config_or_warn(&inst.effective_profile())
        .session
        .name_agent_session
    {
        return;
    }
    // Only an attested direct host executable admits name injection.
    let Some(execution) = execution.filter(|execution| {
        execution
            .inputs
            .runs_host_path_binary(agent.binary, &execution.program)
    }) else {
        return;
    };
    if let Some(flag) = agent.supported_session_name_flag(&execution.host_command()) {
        cmd.push_str(&format!(" {} {}", flag, shell_escape(title)));
    }
}

/// Keep a directly attested host agent's app server under this pane's environment.
fn apply_no_daemon_flag(
    cmd: &mut String,
    agent: Option<&crate::agents::AgentDef>,
    inst: &Instance,
    execution: Option<&super::execution::NativeExecution>,
    unpinned: Option<&UnpinnedCodexLaunch>,
) {
    let Some(agent) = agent else {
        return;
    };
    let (program, probe) = match (execution, unpinned) {
        (Some(execution), _)
            if execution.inputs.container.is_none() && execution.binding.agent == agent.name =>
        {
            (&execution.program, execution.host_command())
        }
        (None, Some(unpinned)) if agent.name == "codex" => {
            (&unpinned.program, unpinned.host_command())
        }
        _ => return,
    };
    let Some(invocation) = parse_launch_command(&inst.get_tool_command()) else {
        return;
    };
    if invocation.words.first().map(String::as_str) != Some(agent.binary) {
        return;
    }
    insert_no_daemon_flag(cmd, agent, program, &probe);
}

fn insert_no_daemon_flag(
    cmd: &mut String,
    agent: &crate::agents::AgentDef,
    program: &std::path::Path,
    probe: &std::process::Command,
) {
    let Some(mut parsed) = parse_launch_command(cmd) else {
        return;
    };
    let words = &mut parsed.words;
    if words.first().map(String::as_str) != program.to_str() {
        return;
    }
    // Past `--` every word is a positional, so only the options before it count.
    let options_end = words.iter().position(|w| w == "--").unwrap_or(words.len());
    let options = &words[1..options_end];
    let Some(flag) = agent.supported_no_daemon_flag(probe, options) else {
        return;
    };
    if options.iter().any(|w| w == flag) {
        return;
    }
    words.insert(options_end, flag.to_owned());
    *cmd = render_launch_command(parsed);
}

/// Write the Pi session-id extension into the app dir and return its path.
///
/// Rewritten when the content differs so an upgrade ships its own version.
pub(super) fn session_identity_extension_path() -> Result<PathBuf> {
    const SOURCE: &str = crate::session::instance::SESSION_IDENTITY_EXTENSION;
    let root = crate::session::get_app_dir()?;
    let rel = Path::new("agent-extensions").join("pi-aoe-session-id.js");
    let path = root.join(&rel);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(SOURCE) {
        crate::session::replace_file_no_follow(&root, &rel, SOURCE.as_bytes())?;
    }
    Ok(path)
}

/// Whether a host `environment` list assigns `PATH`. Entries are either `KEY`
/// (pass AoE's own value through, which cannot redirect a binary lookup) or
/// `KEY=VALUE`, so only the assigning form counts.
pub(super) fn environment_defines_path(environment: &[String]) -> bool {
    environment.iter().any(|entry| {
        entry
            .split_once('=')
            .is_some_and(|(key, _)| key.trim() == "PATH")
    })
}

pub(super) fn build_resume_flags(
    agent: Option<&crate::agents::AgentDef>,
    session_id: &str,
    is_existing_session: bool,
) -> String {
    use crate::agents::ResumeStrategy;

    if !is_valid_session_id(session_id) {
        tracing::warn!(target: "session.store",
            "Refusing to build resume flags: invalid session ID {:?}",
            session_id
        );
        return String::new();
    }
    let Some(agent) = agent else {
        return String::new();
    };
    let Some(support) = agent.session_support.as_ref() else {
        tracing::info!(target: "session.store",
            tool = %agent.name,
            sid = %session_id,
            "session resume is disabled for this agent; stored ID left unused"
        );
        return String::new();
    };
    match &support.resume {
        ResumeStrategy::Flag(flag) => format!("{} {}", flag, session_id),
        ResumeStrategy::FlagPair {
            existing,
            new_session,
        } => {
            let flag = if is_existing_session {
                existing
            } else {
                new_session
            };
            format!("{} {}", flag, session_id)
        }
        ResumeStrategy::Subcommand(sub) => format!("{} {}", sub, session_id),
    }
}

/// Build `agent`'s launch flags for a one-shot terminal fork. Returns the empty string for an
/// unforkable agent, an invalid id, or an agent whose store mints the child over its own API (mirroring
/// `build_resume_flags`'s fail-closed contract).
pub(super) fn build_fork_flags(
    agent: &crate::agents::AgentDef<'_>,
    parent_id: &str,
    child_id: &str,
    generation: crate::agents::AgentGeneration,
) -> String {
    use crate::agents::ForkStrategy;

    if !is_valid_session_id(parent_id) || !is_valid_session_id(child_id) {
        tracing::warn!(target: "session.store",
            "Refusing to build fork flags: invalid id (parent={parent_id:?} child={child_id:?})");
        return String::new();
    }
    let Some(strategy) = agent.fork_strategy.resolve(generation) else {
        return String::new();
    };
    match strategy {
        ForkStrategy::Template(args) => args
            .replace("{parent}", parent_id)
            .replace("{child}", child_id),
        ForkStrategy::PiFork => format!("--fork {parent_id} --session-id {child_id}"),
        ForkStrategy::CodexFork => {
            // Codex mints its own forked id; child_id is unused. The subcommand
            // is inserted after the binary by apply_session_flags.
            format!("fork {parent_id}")
        }
        // The child already exists in the store before this launch, so the
        // command opens it instead of asking the agent to fork.
        ForkStrategy::Flag(fork_flag) => {
            // Resume the parent session (using the agent's own resume flag),
            // then add the fork flag; the agent mints the new id.
            match agent.session_support.as_ref().map(|support| support.resume) {
                Some(crate::agents::ResumeStrategy::Flag(resume_flag)) => {
                    format!("{resume_flag} {parent_id} {fork_flag}")
                }
                _ => String::new(),
            }
        }
        ForkStrategy::ServeFork
        | ForkStrategy::EitherGeneration { .. }
        | ForkStrategy::Unsupported => String::new(),
    }
}

pub(super) struct ParsedLaunchCommand {
    pub(super) words: Vec<String>,
    pub(super) assignments: Vec<(String, String)>,
    pub(super) executable_end: usize,
}

pub(super) fn parse_launch_command(command: &str) -> Option<ParsedLaunchCommand> {
    let mut spans = Vec::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    for (offset, ch) in command.char_indices() {
        if start.is_none() {
            if ch.is_ascii_whitespace() {
                continue;
            }
            start = Some(offset);
        }
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some('\'') if ch == '\'' => quote = None,
            Some('"') if ch == '"' => quote = None,
            Some('"') if ch == '\\' => escaped = true,
            Some(_) => {}
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                '\\' => escaped = true,
                _ if ch.is_ascii_whitespace() => {
                    spans.push((start.take()?, offset));
                }
                _ => {}
            },
        }
    }
    if let Some(start) = start {
        spans.push((start, command.len()));
    }
    let mut words = shell_words::split(command).ok()?;
    if spans.len() != words.len() {
        return None;
    }
    let mut assignments = Vec::new();
    for ((start, end), word) in spans.iter().zip(&words) {
        let raw = &command[*start..*end];
        let Some((key, _)) = raw.split_once('=') else {
            break;
        };
        let mut chars = key.chars();
        if !matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
            || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            break;
        }
        let (_, value) = word.split_once('=')?;
        assignments.push((key.to_owned(), value.to_owned()));
    }
    let executable_end = spans.get(assignments.len())?.1;
    words.drain(..assignments.len());
    Some(ParsedLaunchCommand {
        words,
        assignments,
        executable_end,
    })
}

pub(super) fn render_launch_command(parsed: ParsedLaunchCommand) -> String {
    let command = shell_words::join(parsed.words);
    if parsed.assignments.is_empty() {
        return command;
    }
    let assignments = parsed
        .assignments
        .into_iter()
        .map(|(key, value)| format!("{key}={}", shell_words::quote(&value)))
        .collect::<Vec<_>>()
        .join(" ");
    format!("{assignments} {command}")
}

/// Insert a subcommand at the parsed executable boundary, or append flags.
pub(super) fn splice_subcommand_or_append(
    cmd: &mut String,
    part: &str,
    subcommand_at: Option<usize>,
) {
    cmd.reserve(part.len() + 1);
    if let Some(offset) = subcommand_at {
        cmd.insert_str(offset, part);
        cmd.insert(offset, ' ');
    } else {
        cmd.push(' ');
        cmd.push_str(part);
    }
}

pub(super) fn append_resume_flags(
    agent: Option<&crate::agents::AgentDef>,
    session_id: Option<&str>,
    is_existing_session: bool,
    cmd: &mut String,
    executable_end: usize,
    context: &str,
) -> bool {
    use crate::agents::ResumeStrategy;

    if let Some(session_id) = session_id {
        let resume_part = build_resume_flags(agent, session_id, is_existing_session);
        if resume_part.is_empty() {
            return false;
        }
        let subcommand_at = matches!(
            agent.and_then(|agent| agent.session_support.as_ref()),
            Some(crate::agents::SessionSupport {
                resume: ResumeStrategy::Subcommand(_),
                ..
            })
        )
        .then_some(executable_end);
        splice_subcommand_or_append(cmd, &resume_part, subcommand_at);
        tracing::debug!(target: "session.store", "Added resume flags to {} command: {}", context, resume_part);
        return true;
    }
    false
}

/// Prepend agent-specific environment overrides to a launch command.
///
/// Some terminal agents inherit the parent tmux env, which can carry
/// `NO_COLOR=1` and silently disable their terminal palettes even though the
/// web renderer handles ANSI fine. Unsetting `NO_COLOR` and advertising
/// `TERM=xterm-256color` plus `COLORTERM=truecolor` at launch keeps color on
/// without pinning tools to a specific `FORCE_COLOR` depth.
fn apply_agent_launch_env(cmd: &mut String, agent: Option<&crate::agents::AgentDef>) {
    if !matches!(agent.map(|a| a.name), Some("antigravity" | "codex")) {
        return;
    }

    *cmd = format!(
        "env -u NO_COLOR TERM=xterm-256color COLORTERM=truecolor {}",
        cmd
    );
}

/// Renders the agent's declared `launch.env`. A variable `resolve` has no value
/// for refuses the launch, so the agent never starts without its environment.
pub(super) fn render_declared_launch_env(
    agent: Option<&crate::agents::AgentDef>,
    resolve: impl Fn(&str) -> Option<String>,
) -> Result<Vec<(String, String)>> {
    agent
        .map_or(&[][..], |agent| agent.launch_env)
        .iter()
        .map(|(key, template)| {
            let value =
                aoe_plugin_api::agent_integration::render_launch_template(template, &resolve)
                    .map_err(|error| anyhow::anyhow!("launch.env {key}: {error}"))?;
            Ok(((*key).to_owned(), value))
        })
        .collect()
}

/// Run a script through a dedicated descriptor so its size is not constrained
/// by the per-argument exec limit and the launched agent retains the pane TTY
/// on standard input. The delimiter grows until it cannot close a here-document
/// present in user-controlled command text.
pub(super) fn shell_stdin_command(shell: &str, login: bool, script: &str, stem: &str) -> String {
    let delimiter = heredoc_delimiter(script, stem);
    let flag = if login { "-l " } else { "" };
    format!(
        "{} {flag}/dev/fd/3 3<<'{delimiter}'\n{script}\n{delimiter}",
        shell_escape(shell)
    )
}

fn heredoc_delimiter(body: &str, stem: &str) -> String {
    let mut delimiter = stem.to_owned();
    while body.lines().any(|line| line == delimiter) {
        delimiter.push('_');
    }
    delimiter
}

/// Disable terminal suspension before replacing the pane process with the requested command.
/// Restore cwd and native routing after the login shell's startup files.
pub(super) fn wrap_command_ignore_suspend(
    cmd: &str,
    working_dir: &str,
    routing: &[(String, Option<String>)],
    case_insensitive_routing: &[&str],
) -> String {
    let user = crate::session::environment::user_shell();
    let posix = crate::session::environment::user_posix_shell();
    let mut script = execution_context(working_dir, routing, case_insensitive_routing);
    script.push_str(&format!("stty susp undef\nexec env {cmd}"));
    shell_stdin_command(&posix, user == posix, &script, "AOE_LAUNCH_BODY")
}

fn pin_host_program(cmd: &mut String, snapshot: &std::process::Command) -> Result<()> {
    let mut parsed = parse_launch_command(cmd).context("host program is missing")?;
    *parsed
        .words
        .first_mut()
        .context("host program is missing")? = snapshot
        .get_program()
        .to_str()
        .context("host executable path is not UTF-8")?
        .to_owned();
    *cmd = render_launch_command(parsed);
    Ok(())
}

fn wrap_bound_opencode_command(
    cmd: &str,
    working_dir: &str,
    snapshot: &std::process::Command,
) -> Result<String> {
    let mut environment = Vec::with_capacity(snapshot.get_envs().size_hint().0);
    for (key, value) in snapshot.get_envs() {
        if crate::process::LIVE_PANE_ENV_KEYS
            .iter()
            .any(|live| key == std::ffi::OsStr::new(live))
        {
            continue;
        }
        if let Some(value) = value {
            environment.push((
                crate::process::frozen_environment_value(key),
                crate::process::frozen_environment_value(value),
            ));
        }
    }
    let cwd = snapshot
        .get_current_dir()
        .and_then(std::path::Path::to_str)
        .context("OpenCode launch cwd is not UTF-8")?;
    let argv = shell_words::split(cmd).context("parsing OpenCode launch argv")?;
    let payload = serde_json::to_string(&crate::process::NativeLaunchPayload {
        argv,
        cwd,
        environment,
        tool: None,
        yolo: None,
    })?;
    wrap_opencode_payload(&payload, working_dir, true)
}

fn deferred_yolo_declaration(
    agent: Option<&crate::agents::AgentDef>,
) -> Option<aoe_plugin_api::agent_integration::AgentYoloDeclaration> {
    use crate::agents::YoloMode;
    use aoe_plugin_api::agent_integration::AgentYoloDeclaration as Declared;
    fn declaration(mode: &YoloMode, legacy_help_flag: Option<&str>) -> Declared {
        match mode {
            YoloMode::CliFlag(flag) => Declared::Flag {
                flag: (*flag).to_owned(),
            },
            YoloMode::EnvVar(key, value) => Declared::Env {
                key: (*key).to_owned(),
                value: (*value).to_owned(),
            },
            YoloMode::AlwaysYolo => Declared::Always,
            YoloMode::EitherGeneration { legacy, current } => Declared::EitherGeneration {
                legacy_help_flag: legacy_help_flag.map(str::to_owned),
                legacy: Box::new(declaration(legacy, None)),
                current: Box::new(declaration(current, None)),
            },
        }
    }
    let agent = agent?;
    Some(declaration(agent.yolo.as_ref()?, agent.legacy_help_flag))
}

fn wrap_unbound_opencode_yolo_command(
    cmd: &str,
    working_dir: &str,
    overrides: &[(String, String)],
    agent: Option<&crate::agents::AgentDef>,
) -> Result<String> {
    let payload = serde_json::to_string(&crate::process::NativeLaunchPayload {
        argv: shell_words::split(cmd)?,
        cwd: working_dir,
        environment: overrides
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect(),
        tool: Some(agent.map_or("", |agent| agent.name).to_owned()),
        yolo: deferred_yolo_declaration(agent),
    })?;
    wrap_opencode_payload(&payload, working_dir, false)
}

fn wrap_opencode_payload(payload: &str, working_dir: &str, frozen: bool) -> Result<String> {
    let user = crate::session::environment::user_shell();
    let posix = crate::session::environment::user_posix_shell();
    let mut script = execution_context(working_dir, &[], &[]);
    script.push_str("stty susp undef\n");
    if frozen {
        script.push_str("set --");
        for key in crate::process::LIVE_PANE_ENV_KEYS {
            script.push_str(&format!(
                "\nif [ \"${{{key}+x}}\" = x ]; then set -- \"$@\" \"{key}=${key}\"; fi"
            ));
        }
        script.push_str("\nexec /usr/bin/env -i -- \"$@\" ");
    } else {
        script.push_str("exec ");
    }
    let delimiter = heredoc_delimiter(payload, "AOE_NATIVE_LAUNCH");
    let executable = crate::process::executable_for_native_launch()
        .context("resolving AoE executable for native launch")?;
    let executable = executable
        .to_str()
        .context("AoE executable path is not UTF-8")?;
    let helper = if frozen {
        "__frozen-env"
    } else {
        "__opencode-yolo"
    };
    script.push_str(&format!(
        "{} {helper} 3<&- 4<<'{delimiter}'\n{payload}\n{delimiter}",
        crate::session::environment::shell_escape_script_word(executable)
    ));
    Ok(shell_stdin_command(
        &posix,
        user == posix,
        &script,
        "AOE_LAUNCH_BODY",
    ))
}

fn execution_context(
    working_dir: &str,
    routing: &[(String, Option<String>)],
    case_insensitive_routing: &[&str],
) -> String {
    let mut script = format!(
        "cd {} || exit 1\n",
        crate::session::environment::shell_escape_script_word(working_dir)
    );
    if !case_insensitive_routing.is_empty() {
        script.push_str(
            "eval \"$(unset aoe_key aoe_value || { printf 'exit 1\\n'; exit 1; }\nset | while IFS='=' read -r aoe_key aoe_value; do\ncase \"$aoe_key\" in\n",
        );
        let mut retained = routing
            .iter()
            .filter(|(key, value)| {
                value.is_some()
                    && case_insensitive_routing
                        .iter()
                        .any(|name| key.eq_ignore_ascii_case(name))
            })
            .peekable();
        if retained.peek().is_some() {
            for (index, (key, _)) in retained.enumerate() {
                if index != 0 {
                    script.push('|');
                }
                script.push_str(key);
            }
            script.push_str(") ;;\n");
        }
        for (index, key) in case_insensitive_routing.iter().enumerate() {
            if index != 0 {
                script.push('|');
            }
            for byte in key.bytes() {
                if byte.is_ascii_alphabetic() {
                    script.push('[');
                    script.push(byte.to_ascii_lowercase() as char);
                    script.push(byte.to_ascii_uppercase() as char);
                    script.push(']');
                } else {
                    script.push(byte as char);
                }
            }
        }
        script
            .push_str(") printf 'unset %s || exit 1\\n' \"$aoe_key\";;\nesac\ndone)\" || exit 1\n");
    }
    for (key, value) in routing {
        match value {
            Some(value) => {
                let value = crate::session::environment::shell_escape_script_word(value);
                script.push_str(&format!(
                    "if [ \"${{{key}+x}}\" = x ] && [ \"${key}\" = {value} ]; then\nexport {key} || exit 1\nelse\nexport {key}={value} || exit 1\nfi\n"
                ));
            }
            None => script.push_str(&format!("unset {key} || exit 1\n")),
        }
    }
    script
}

fn wrap_native_container_command(
    cmd: &str,
    execution: Option<&super::execution::NativeExecution>,
    cwd: &str,
) -> Result<String> {
    let mut script = execution_context(
        cwd,
        execution.map_or(&[][..], |execution| execution.routing.as_slice()),
        execution.map_or(&[][..], |execution| execution.case_insensitive_routing),
    );
    script.push_str(&format!("exec env {cmd}"));
    Ok(format!(
        "/bin/sh -c {}",
        crate::session::environment::shell_escape_script_word(&script)
    ))
}

fn startup_turns_of(
    agent: &crate::agents::AgentDef<'_>,
) -> Option<crate::session::capture::StartupTurnOptions> {
    agent
        .startup_turns
        .map(crate::session::capture::StartupTurnOptions::from)
}

impl Instance {
    /// The record a launch with no execution leaves for a restart's container stop. Reading the
    /// container's id is best effort: without it the launch goes ahead unrecorded.
    fn record_sandbox_launch(
        &self,
        launch_id: &str,
        runtime: Option<&crate::containers::RuntimeExecutionSnapshot>,
        container_name: Option<&str>,
    ) -> Option<super::SandboxLaunch> {
        let (runtime, name) = (runtime?, container_name?);
        match crate::containers::ContainerExecutionSnapshot::capture(runtime.clone(), name) {
            Ok(container) => Some(super::SandboxLaunch {
                launch_id: launch_id.to_owned(),
                container,
            }),
            Err(error) => {
                tracing::warn!(target: "session.lifecycle", session = %self.id, error = %format_args!("{error:#}"), "sandboxed launch left unrecorded; a restart cannot stop its container processes");
                None
            }
        }
    }

    fn sandbox_launch_context(
        &self,
        agent: Option<&crate::agents::AgentDef>,
        execution: Option<&super::execution::NativeExecution>,
        runtime: &crate::containers::RuntimeExecutionSnapshot,
        container: &str,
        environment: &crate::session::environment::DockerExecEnv,
        cwd: &str,
    ) -> super::execution::AgentLaunchContext<'static> {
        use crate::agents::AgentGeneration;
        let generation = if agent.is_none_or(|agent| !agent.spans_agent_generations) {
            AgentGeneration::Current
        } else {
            let probe = || -> Result<AgentGeneration> {
                let agent = agent.context("sandbox agent is unavailable")?;
                anyhow::ensure!(
                    execution.is_some()
                        || self.launch_invokes_resolved_agent_directly(agent)
                        || self
                            .execution_agent()
                            .is_ok_and(|actual| actual.name == agent.name),
                    "sandbox executable identity is unprovable"
                );
                anyhow::ensure!(
                    !Self::contains_active_shell_syntax(&self.get_tool_command())
                        && !Self::contains_active_shell_syntax(&self.extra_args),
                    "sandbox command contains active shell syntax"
                );
                let parsed = parse_launch_command(&self.get_tool_command())
                    .context("sandbox command is unparseable")?;
                let program = execution
                    .map(|execution| execution.program.as_os_str())
                    .or_else(|| parsed.words.first().map(std::ffi::OsStr::new))
                    .context("sandbox executable is missing")?
                    .to_str()
                    .context("sandbox executable is not UTF-8")?;
                let routing = execution.map_or(&[][..], |execution| execution.routing.as_slice());
                let env_file = crate::session::environment::container_env_file(
                    environment
                        .env
                        .iter()
                        .map(|(key, value)| (key.as_str(), value.as_str()))
                        .chain(routing.iter().filter_map(|(key, value)| {
                            value.as_deref().map(|value| (key.as_str(), value))
                        })),
                )?;
                let mut script = String::new();
                for (key, value) in routing {
                    if value.is_none() {
                        script.push_str(&format!(
                            "unset {}; ",
                            crate::session::environment::shell_escape_script_word(key)
                        ));
                    }
                }
                script.push_str(&format!(
                    "exec {} --help",
                    crate::session::environment::shell_escape_script_word(program)
                ));
                let args = ["/bin/sh".to_owned(), "-c".to_owned(), script];
                let mut command =
                    runtime.exec_with_env_file(container, cwd, &args, env_file.path());
                command.stdin(std::process::Stdio::null());
                let output = crate::process::run_with_timeout(
                    &mut command,
                    std::time::Duration::from_secs(5),
                )?
                .context("sandbox help timed out")?;
                anyhow::ensure!(
                    output.status.success(),
                    "sandbox help exited unsuccessfully"
                );
                let mut bytes = output.stdout;
                if !output.stderr.is_empty() {
                    if !bytes.is_empty() {
                        bytes.push(b'\n');
                    }
                    bytes.extend(output.stderr);
                }
                let help = String::from_utf8(bytes).context("sandbox help is not UTF-8")?;
                Ok(crate::agents::agent_generation_from_help(
                    &help,
                    agent.legacy_help_flag(),
                ))
            };
            match probe() {
                Ok(generation) => generation,
                Err(error) => {
                    tracing::warn!(target: "session.store", %error, "sandbox generation could not be established");
                    AgentGeneration::Unknown
                }
            }
        };
        super::execution::AgentLaunchContext::resolved(generation)
    }

    pub fn has_custom_command(&self) -> bool {
        if !self.extra_args.is_empty() {
            return true;
        }
        self.has_command_override()
    }

    /// True only when the launch command differs from the agent's default
    /// binary (ignores extra_args). Use this for status-detection and
    /// restart guards where only a wrapper script matters.
    pub fn has_command_override(&self) -> bool {
        if self.command.is_empty() {
            return false;
        }
        crate::agents::execution_definition(&self.tool, &self.command)
            .map(|a| self.command != a.binary)
            .unwrap_or(true)
    }

    pub fn expects_shell(&self) -> bool {
        crate::tmux::utils::is_shell_command(&self.get_tool_command())
    }

    /// As [`Self::expects_shell`], with the caller's declaration lookup.
    pub fn expects_shell_with(
        &self,
        declared: Option<&crate::plugin::agent_integration::DeclaredAgent>,
    ) -> bool {
        if !self.command.is_empty() {
            return crate::tmux::utils::is_shell_command(&self.command);
        }
        crate::tmux::utils::is_shell_command(&self.tool_command_with(declared))
    }

    pub fn get_tool_command(&self) -> std::borrow::Cow<'_, str> {
        if !self.command.is_empty() {
            return std::borrow::Cow::Borrowed(&self.command);
        }
        self.get_default_tool_command()
    }

    /// The command this session launches when it stores no override, which is also what a
    /// restart that clears the command runs.
    pub fn get_default_tool_command(&self) -> std::borrow::Cow<'_, str> {
        self.tool_command_with(self.declared_agent().as_ref())
    }

    /// The command for an empty `self.command`, given the caller's declaration lookup.
    pub(super) fn tool_command_with(
        &self,
        declared: Option<&crate::plugin::agent_integration::DeclaredAgent>,
    ) -> std::borrow::Cow<'_, str> {
        if let Some(command) =
            declared.and_then(|declared| declared.contribution().command.as_ref())
        {
            return std::borrow::Cow::Owned(command.clone());
        }
        std::borrow::Cow::Borrowed(
            crate::agents::get_agent(&self.tool)
                .or_else(|| {
                    crate::plugin::bundled_agents::definitions()
                        .find(|agent| agent.name == self.tool)
                })
                .map(|a| a.binary)
                .unwrap_or("bash"),
        )
    }

    /// The text searched for a user-selected `--agent NAME` flag: both the
    /// command override (where a custom command like `kiro-cli chat --agent x`
    /// may live) and the extra-args field (the usual place). Joined so a flag
    /// in either is found.
    pub(super) fn selected_agent_args(&self) -> String {
        if self.command.is_empty() {
            self.extra_args.clone()
        } else if self.extra_args.is_empty() {
            self.command.clone()
        } else {
            format!("{} {}", self.command, self.extra_args)
        }
    }

    /// The command a Terminal launch runs: the override verbatim, else the declared plugin
    /// agent's command, else the agent registry row, else the bundled definition. `None` when
    /// nothing names one, which is the only case [`Self::get_launch_command`] falls back to a
    /// shell.
    fn resolved_launch_command(&self) -> Option<String> {
        if !self.command.is_empty() {
            return Some(self.command.clone());
        }
        self.declared_agent()
            .and_then(|declared| declared.contribution().command.clone())
            .or_else(|| {
                crate::agents::get_agent(&self.tool)
                    .or_else(|| {
                        crate::plugin::bundled_agents::definitions()
                            .find(|agent| agent.name == self.tool)
                    })
                    .map(|agent| agent.launch_base_command())
            })
    }

    /// Whether a Terminal launch resolves a command of its own, rather than the bare-shell
    /// fallback `Self::get_launch_command` takes when nothing names one. A blank command
    /// resolves nothing.
    pub fn terminal_launch_resolves_command(&self) -> bool {
        self.resolved_launch_command()
            .is_some_and(|command| !command.trim().is_empty())
    }

    /// Launch command including any agent `launch_subcommand` (e.g.
    /// `kiro-cli chat`). A user command override takes precedence verbatim and
    /// the subcommand is not applied to it. Used when assembling the launch
    /// command so subcommand-scoped flags (yolo, resume) parse correctly.
    pub(super) fn get_launch_command(&self) -> String {
        self.resolved_launch_command()
            .unwrap_or_else(|| "bash".to_string())
    }

    pub(super) fn resolve_launch_execution(
        &self,
    ) -> Result<Option<super::execution::NativeExecution>> {
        self.resolve_launch_routing()
            .map(|(execution, _)| execution)
    }

    /// Whether a Terminal launch can attest the conversation this row stores. The launch
    /// refuses to replace one it cannot, so a switch checks this before it retires anything.
    pub fn terminal_resume_attested(&self) -> bool {
        let Ok((execution, _)) = self.resolve_launch_routing() else {
            return false;
        };
        match execution {
            Some(execution) if self.launch_validates_target() => self
                .validate_conversation_target(
                    &execution.binding,
                    execution.target_session_id.as_deref(),
                )
                .is_ok(),
            _ => true,
        }
    }

    /// Whether the launch checks the stored conversation's binding against its execution.
    fn launch_validates_target(&self) -> bool {
        !matches!(self.resume_intent, ResumeIntent::Default)
            || self
                .conversation_target()
                .and_then(|(_, binding, _)| binding)
                .is_some_and(ConversationBinding::is_known)
    }

    /// The unpinned routing a verified rollout admits despite `error`, if any.
    fn verified_codex_resume_routing(
        &self,
        error: &anyhow::Error,
        sid: &str,
        binding: Option<&ConversationBinding>,
    ) -> Result<Option<LaunchRouting>, CodexRolloutScanLimit> {
        if let Some(store) = Self::unpinned_codex_resume_store(error, sid, binding)? {
            return Ok(Some((None, Some(store.clone()))));
        }
        Ok(self
            .sandboxed_codex_resume_admitted(error, sid, binding)?
            .then_some((None, None)))
    }

    /// Whether a Default resume may pass its id on although no execution resolved: the id records
    /// none to compare with, and either this runtime never provides one or the launch that used the
    /// id last resolved none. Prime never resumes without an attested execution.
    fn resumes_unbound(
        &self,
        error: &anyhow::Error,
        binding: Option<&ConversationBinding>,
    ) -> bool {
        binding.is_none_or(|binding| binding.execution.is_none())
            && (error.is::<UnattestableContainer>() || self.unresolved_launch.is_some())
            && self.supports_native_resume()
            && self
                .default_selector_agent()
                .is_none_or(|agent| agent.name != "prime-agent")
    }

    /// Refuse a Default resume of an id whose last launch resolved no execution once something
    /// other than that launch's plugin provides the tool: the id has no binding to validate. A
    /// pin or a fork is validated against its own binding instead.
    pub(crate) fn ensure_unresolved_id_keeps_its_plugin(&self) -> Result<()> {
        let (Some(launch), Some((sid, _, false))) =
            (&self.unresolved_launch, self.conversation_target())
        else {
            return Ok(());
        };
        let same = match self.declared_agent() {
            Some(agent) => agent.plugin_id() == launch.plugin,
            // A user command with no native agent does not consume a stored ID.
            None => self.status_agent().is_none() && self.default_selector_agent().is_none(),
        };
        if same {
            return Ok(());
        }
        Err(anyhow::anyhow!(
            "conversation {sid} belongs to plugin {}, which no longer provides {}, so it was not started and the conversation is kept. Restore that plugin to resume it, or run aoe session set-session-id {} \"\" and start the session again, which begins a new conversation",
            launch.plugin, self.tool, self.id
        )
        .context(ManagedResumeRefused(ManagedResumeCause::PluginReplaced)))
    }

    /// The execution to pin, or for an unpinned launch the executable and
    /// routing that keep it on the store its conversation was verified in. An
    /// admitted sandbox has neither: its container already routes to its store.
    fn resolve_launch_routing(&self) -> Result<LaunchRouting> {
        self.ensure_unresolved_id_keeps_its_plugin()?;
        if let Some(execution) = self.resolve_host_terminal_takeover()? {
            return Ok((Some(execution), None));
        }
        let target = self.conversation_target();
        let mut resolved = self.resolve_native_execution(target);
        if let (Err(error), Some((sid, binding, false))) = (&resolved, target) {
            match self.verified_codex_resume_routing(error, sid, binding) {
                Ok(Some(routing)) => {
                    tracing::info!(target: "session.store", error = %error, "resuming a verified Codex rollout without a pinned execution");
                    return Ok(routing);
                }
                Ok(None) => {}
                Err(limit) => resolved = Err(UnattestedCodexPolicy::from(limit).into()),
            }
        }
        let execution = match (resolved, target) {
            (Ok(execution), _) => Ok(Some(execution)),
            (Err(error), Some((sid, binding, explicit)))
                if explicit
                    || ((self.status_agent().is_some()
                        || self.default_selector_agent().is_some()
                        || binding.is_some_and(ConversationBinding::is_known))
                        && !self.resumes_unbound(&error, binding)) =>
            {
                if !matches!(self.resume_intent, ResumeIntent::Default) {
                    return Err(error);
                }
                let cause = super::resume::managed_resume_cause(&error);
                let recovery = if cause == ManagedResumeCause::CodexConversationUnverified {
                    format!("restore a verifiable context, or clear it with aoe session set-session-id {} \"\", restart, and run /resume {sid} in Codex", self.id)
                } else {
                    format!("restore the original agent configuration and store, or rebind with aoe session set-session-id {} {sid} (use --store with the exact store or transcript where required)", self.id)
                };
                Err(error
                    .context(format!(
                        "cannot attest execution context for managed conversation {sid}; launch refused without replacing it; {recovery}"
                    ))
                    .context(ManagedResumeRefused(cause)))
            }
            (Err(error), _)
                if self.default_selector_agent().is_some_and(|agent| {
                    agent.name == "prime-agent"
                        && self.launch_invokes_resolved_agent_directly(agent)
                        && (target.is_some() || self.prime_agent_launch_options().is_some())
                }) =>
            {
                Err(error)
            }
            // A user command with no native agent does not consume a stored ID.
            (Err(error), _) => {
                tracing::debug!(target: "session.store", error = %error, "native execution unavailable; using native launch flags");
                Ok(None)
            }
        };
        execution.map(|execution| (execution, None))
    }

    #[cfg(test)]
    pub(super) fn prepare_launch_command(
        &mut self,
        expected_conversation: ConversationState,
    ) -> Result<PreparedLaunch> {
        let file_watch = crate::file_watch::FileWatchService::noop();
        self.prepare_launch_command_in(CaptureStorage::Profiles(&file_watch), expected_conversation)
    }

    pub(super) fn prepare_launch_command_in(
        &mut self,
        stores: CaptureStorage<'_>,
        expected_conversation: ConversationState,
    ) -> Result<PreparedLaunch> {
        let sandbox_context_reset = match self.resolved_agent() {
            Some(agent) => {
                crate::migrations::v033_isolate_sandbox_content::prepare_terminal_launch_context(
                    self, agent.name,
                )?
            }
            None => None,
        };
        let mut expected_conversation = if sandbox_context_reset.is_some() {
            self.conversation_state()
        } else {
            expected_conversation
        };
        let expected_prior_omp_generation = self.omp_capture_generation.clone();
        let prior_failure = self.resume_failure();
        let selects_fresh = self.resume_intent == ResumeIntent::Cleared;
        let preparation = (|| -> Result<_> {
            if matches!(self.resume_intent, ResumeIntent::Default) {
                if let Some(observation) = self.capture_freshest_conversation_in(stores) {
                    self.apply_conversation_observation(&observation);
                }
            }
            let restored = self.restore_unwritten_fork()?;
            let refuse = |error| super::resume::refuse_restored_fork(restored, error);
            let validate_target = self.launch_validates_target();
            let managed = !matches!(self.resume_intent, ResumeIntent::Cleared)
                && (self.agent_session_id.is_some()
                    || matches!(
                        self.resume_intent,
                        ResumeIntent::Use(_) | ResumeIntent::Fork { .. }
                    ));
            let mut handoff_prior = None;
            let (execution, unpinned) = self.resolve_launch_routing().map_err(refuse)?;
            if let Some(execution) = execution.as_ref() {
                handoff_prior = self.hand_off_fork_parent(execution)?;
                if validate_target {
                    self.validate_conversation_target(
                        &execution.binding,
                        execution.target_session_id.as_deref(),
                    )
                    .map_err(refuse)?;
                }
            }
            let prior_canonical = if handoff_prior.is_some() {
                handoff_prior
            } else if let Some(target) = execution
                .as_ref()
                .and_then(|execution| execution.resolved_target_session_id.as_ref())
            {
                let prior = self.conversation_state();
                let mut binding = self
                    .conversation_target()
                    .and_then(|(_, binding, _)| binding)
                    .context("resolved Hermes target has no validated binding")?
                    .clone();
                binding.session_id.clone_from(target);
                if matches!(self.resume_intent, ResumeIntent::Use(_)) {
                    self.resume_intent = ResumeIntent::Use(target.clone());
                    self.resume_binding = Some(binding.clone());
                }
                self.set_agent_conversation(
                    Some(target.clone()),
                    Some(binding),
                    self.pi_session_path.clone(),
                );
                Some(prior)
            } else {
                None
            };
            let parts = self.build_launch_command_in(
                stores,
                execution.as_ref(),
                unpinned.as_ref(),
                &mut expected_conversation,
            )?;
            if (managed || parts.is_existing) && validate_target {
                if let Some(execution) = execution.as_ref() {
                    self.validate_conversation_target(
                        &execution.binding,
                        execution
                            .resolved_target_session_id
                            .as_deref()
                            .or(execution.target_session_id.as_deref()),
                    )?;
                }
            }
            let canonical_conversation = prior_canonical.map(|prior| {
                let canonical = self.conversation_state();
                self.adopt_conversation_state(prior);
                canonical
            });
            Ok((parts, execution, canonical_conversation))
        })();
        let (
            LaunchCommandParts {
                command,
                is_existing,
                omp_capture_plan,
                mut launch_env,
                fork_mints_child,
                fork_child_capturable,
                launch_id: _,
                sandbox_launch,
                unresolved_launch,
                launch_declaration,
            },
            mut execution,
            canonical_conversation,
        ) = match preparation {
            Ok(prepared) => prepared,
            Err(error) => {
                self.adopt_conversation_state(expected_conversation);
                self.set_resume_failure(prior_failure);
                self.omp_capture_generation = expected_prior_omp_generation;
                return Err(error);
            }
        };
        if let Some(execution) = execution.as_mut() {
            launch_env.pane = std::mem::take(&mut execution.inputs.pane_env);
            launch_env.container = execution
                .inputs
                .docker_env
                .take()
                .map(|environment| environment.env)
                .unwrap_or_default();
        }
        if omp_capture_plan.is_some() && !self.is_sandboxed() {
            launch_env.pane.extend(omp_host_routing_environment(
                &self.resolved_host_environment(),
            ));
        }
        let require_conversation_publication = selects_fresh
            || (execution
                .as_ref()
                .is_some_and(|execution| execution.binding.agent == "opencode")
                && !fork_mints_child
                && self.stored_fork_child().is_some());
        Ok(PreparedLaunch {
            command,
            is_existing,
            omp_capture_plan,
            launch_env,
            fork_mints_child,
            fork_child_capturable,
            expected_conversation,
            canonical_conversation,
            expected_prior_omp_generation,
            sandbox_context_reset,
            execution,
            sandbox_launch,
            unresolved_launch,
            launch_declaration,
            require_conversation_publication,
        })
    }

    /// Carry a captured native Prime root across pane teardown.
    #[cfg(test)]
    pub(super) fn refresh_prepared_prime_launch_after_pane_stop(
        &mut self,
        prepared: PreparedLaunch,
        publication: Option<PrimeRootPublication>,
    ) -> Result<PreparedLaunch> {
        let file_watch = crate::file_watch::FileWatchService::noop();
        self.refresh_prepared_prime_launch_after_pane_stop_in(
            CaptureStorage::Profiles(&file_watch),
            prepared,
            publication,
        )
    }

    pub(super) fn refresh_prepared_prime_launch_after_pane_stop_in(
        &mut self,
        stores: CaptureStorage<'_>,
        prepared: PreparedLaunch,
        publication: Option<PrimeRootPublication>,
    ) -> Result<PreparedLaunch> {
        if publication.is_none()
            && prepared
                .execution
                .as_ref()
                .and_then(|execution| prime_runtime_for_capture(execution.capture.as_ref()))
                .is_none()
        {
            return Ok(prepared);
        }
        // Preserve the already adopted child across the second preparation.
        if !prepared.is_existing && self.stored_fork_child().is_none() {
            self.set_agent_conversation(
                prepared.expected_conversation.session_id.clone(),
                prepared.expected_conversation.binding.clone(),
                prepared.expected_conversation.pi_session_path.clone(),
            );
        }
        self.absorb_published_prime_session(publication);
        let mut refreshed =
            self.prepare_launch_command_in(stores, prepared.expected_conversation)?;
        refreshed.require_conversation_publication |= prepared.require_conversation_publication;
        refreshed.expected_prior_omp_generation = prepared.expected_prior_omp_generation;
        Ok(refreshed)
    }

    /// Construct the command only after hook execution has completed. Keeping this phase hook-free
    /// prevents a revalidation retry from replaying user code while the lifecycle lock is held.
    #[cfg(test)]
    pub(super) fn build_launch_command(
        &mut self,
        execution: Option<&super::execution::NativeExecution>,
        expected: &mut ConversationState,
    ) -> Result<LaunchCommandParts> {
        let file_watch = crate::file_watch::FileWatchService::noop();
        self.build_launch_command_in(
            CaptureStorage::Profiles(&file_watch),
            execution,
            None,
            expected,
        )
    }

    /// The effective agent definition: a declaration answers for its tool, otherwise the
    /// native definition, then the legacy selector one. Managed validation resolves the same
    /// way, so launch filtering and validation read one agent.
    fn effective_agent<R>(
        &self,
        use_agent: impl FnOnce(&crate::agents::AgentDef<'_>) -> R,
    ) -> Option<R> {
        if let Some(declared) = self.declared_agent() {
            return declared.with_definition(use_agent);
        }
        self.resolved_agent()
            .or_else(|| self.legacy_default_selector_agent())
            .map(use_agent)
    }

    /// The options this launch's agent declares for its startup turns, which the relaunch
    /// classifier must not guess about: a switch takes no value, a value option takes the
    /// next word.
    pub fn startup_turns(&self) -> Option<crate::session::capture::StartupTurnOptions> {
        self.effective_agent(startup_turns_of).flatten()
    }

    /// Whether this launch's agent reads a positional word as a startup turn. Only such a
    /// launch strips one or owes a replacement.
    pub fn declares_startup_turns(&self) -> bool {
        self.startup_turns().is_some()
    }

    /// The stored command with a positional startup prompt removed, for a relaunch that
    /// replays a conversation which already received it. A declaration or override can carry
    /// the prompt in its own argv (`omp --model haiku 'review this patch'`), not only in
    /// `extra_args`, and the frozen command would otherwise send that turn again.
    ///
    /// With `command_delivered_turns` set, only those leading words drop.
    fn launch_base_command(&self, supplied: String) -> String {
        if !self.conversation_state().replays_startup_prompt() {
            return supplied;
        }
        let stripped = self.effective_agent(|agent| {
            agent.startup_turns.and_then(|turns| {
                crate::session::capture::strip_startup_prompt(
                    &supplied,
                    agent.binary,
                    self.command_delivered_turns.as_deref(),
                    &crate::session::capture::StartupTurnOptions::from(turns),
                )
            })
        });
        stripped.flatten().unwrap_or(supplied)
    }

    /// The tool command, with the selected declaration's command standing in for the default
    /// of a blank stored command.
    pub(super) fn tool_command_from(
        &self,
        selected_command: Option<&str>,
    ) -> std::borrow::Cow<'_, str> {
        match selected_command {
            Some(command) if self.command.is_empty() => std::borrow::Cow::Owned(command.to_owned()),
            _ => self.get_tool_command(),
        }
    }

    /// The launch command, with the selected declaration's command standing in for the default
    /// of a blank stored command so one declaration answers for both command and owner.
    fn launch_command_from(&self, selected_command: Option<&str>) -> String {
        match selected_command {
            Some(command) if self.command.is_empty() => command.to_owned(),
            _ => self.get_launch_command(),
        }
    }

    /// Launch arguments for this launch. `omp` sends a bare word as a turn, so a
    /// positional startup prompt is dropped only when this launch replays the
    /// conversation that already received it. With `extra_args_delivered_turns` set, only
    /// those leading words drop.
    fn launch_extra_args(&self, selected_command: Option<&str>) -> String {
        if !self.declares_startup_turns() || !self.conversation_state().replays_startup_prompt() {
            return self.extra_args.clone();
        }
        let Ok(command) = shell_words::split(&self.launch_command_from(selected_command)) else {
            return self.extra_args.clone();
        };
        let declared = self.startup_turns().unwrap_or_default();
        let Some(stripped) = crate::session::capture::strip_startup_messages(
            &command,
            &self.extra_args,
            self.extra_args_delivered_turns.as_deref(),
            &declared,
        ) else {
            return self.extra_args.clone();
        };
        if stripped != self.extra_args {
            tracing::info!(
                target: "session.store",
                instance = %self.id,
                "relaunched conversation already received this OMP startup prompt; not sending it again"
            );
        }
        stripped
    }

    /// `unpinned` applies to a host launch only when `execution` is absent.
    pub(super) fn build_launch_command_in(
        &mut self,
        stores: CaptureStorage<'_>,
        execution: Option<&super::execution::NativeExecution>,
        unpinned: Option<&UnpinnedCodexLaunch>,
        expected: &mut ConversationState,
    ) -> Result<LaunchCommandParts> {
        if self.tool == "omp" && !self.has_command_override() {
            reject_omp_secret_args(&crate::session::config::quote_model_value_in_args(
                &self.extra_args,
            ))?;
        }
        if let Some(super::execution::NativeAgent::Declared(declared)) =
            execution.map(|execution| &execution.agent)
        {
            return self.build_declared_launch_in(declared, stores, execution, unpinned, expected);
        }
        if execution.is_none() && crate::agents::get_agent(&self.tool).is_none() {
            let config = crate::session::config::repo_config::resolve_config_with_repo(
                &self.effective_profile(),
                std::path::Path::new(&self.project_path),
            )?;
            if !config
                .session
                .agent_command_override
                .get(&self.tool)
                .is_some_and(|command| !command.trim().is_empty())
            {
                let declared = crate::plugin::agent_integration::declared_agent(
                    crate::plugin::registry(),
                    &self.tool,
                    config
                        .session
                        .custom_agents
                        .iter()
                        .filter(|(_, command)| !command.trim().is_empty())
                        .map(|(name, _)| name.as_str()),
                );
                if let Some(declared) = declared.filter(|agent| {
                    self.command.is_empty()
                        || agent.contribution().command.as_deref() == Some(self.command.as_str())
                }) {
                    return self.build_declared_launch_in(
                        &declared, stores, execution, unpinned, expected,
                    );
                }
            }
        }
        let agent = execution
            .and_then(|execution| execution.agent.builtin())
            .or_else(|| self.default_selector_agent());
        self.build_launch_command_for_agent_in(stores, execution, unpinned, expected, agent, None)
    }

    /// Launch through `declared` and record it as the owner when it takes over a bundled tool.
    fn build_declared_launch_in(
        &mut self,
        declared: &crate::plugin::agent_integration::DeclaredAgent,
        stores: CaptureStorage<'_>,
        execution: Option<&super::execution::NativeExecution>,
        unpinned: Option<&UnpinnedCodexLaunch>,
        expected: &mut ConversationState,
    ) -> Result<LaunchCommandParts> {
        let selected_command = declared.contribution().command.clone();
        let mut parts = declared
            .with_definition(|agent| {
                self.build_launch_command_for_agent_in(
                    stores,
                    execution,
                    unpinned,
                    expected,
                    Some(agent),
                    selected_command.as_deref(),
                )
            })
            .context("invalid agent declaration")??;
        parts.launch_declaration = self.launch_owner(declared);
        // Only a launch that can carry an id needs a record of the one it ran with.
        parts.unresolved_launch = (execution.is_none()
            && (declared.contribution().session_id.is_some()
                || declared.preassigns_in(self.is_sandboxed()))
            && self.supports_native_resume())
        .then(|| super::UnresolvedLaunch {
            launch_id: parts.launch_id.clone(),
            plugin: declared.plugin_id().to_owned(),
            capture_current: true,
        });
        Ok(parts)
    }

    fn build_launch_command_for_agent_in(
        &mut self,
        stores: CaptureStorage<'_>,
        execution: Option<&super::execution::NativeExecution>,
        unpinned: Option<&UnpinnedCodexLaunch>,
        expected: &mut ConversationState,
        agent: Option<&crate::agents::AgentDef>,
        selected_command: Option<&str>,
    ) -> Result<LaunchCommandParts> {
        let parts = if self.is_sandboxed() {
            let sandbox = self
                .sandbox_info
                .as_ref()
                .context("sandbox_info missing for sandboxed instance")?;
            let fallback_container_name =
                execution.is_none().then(|| sandbox.container_name.clone());
            let snapshot = execution.and_then(|execution| execution.inputs.container.as_ref());
            let fallback_runtime = execution
                .is_none()
                .then(|| crate::containers::RuntimeExecutionSnapshot::capture(&sandbox.runtime()))
                .transpose()?;
            let runtime = snapshot
                .map(|snapshot| &snapshot.runtime)
                .or(fallback_runtime.as_ref())
                .context("prepared sandbox transport is missing")?;
            let container = snapshot
                .map(|snapshot| snapshot.id.as_str())
                .or(fallback_container_name.as_deref())
                .context("sandbox identity is missing")?;
            let fallback_identity = execution
                .is_none()
                .then(|| self.identity_extension_launch())
                .flatten();
            let identity_extension = execution
                .and_then(|execution| execution.inputs.identity_extension.as_ref())
                .or(fallback_identity.as_ref());
            let launch_id = launch_id_of(execution);
            let fallback_environment = if execution.is_none() {
                let uses_instance_dir = agent.is_some_and(|agent| {
                    agent
                        .launch_env
                        .iter()
                        .any(|(_, template)| template.contains("{instance_dir}"))
                });
                let mounts = if uses_instance_dir {
                    crate::containers::ContainerExecutionSnapshot::capture(
                        runtime.clone(),
                        container,
                    )?
                    .mounts
                } else {
                    Vec::new()
                };
                Some(self.sandbox_launch_environment(
                    agent,
                    identity_extension,
                    &self.effective_profile(),
                    Some(&launch_id),
                    &crate::session::config::repo_config::resolve_config_with_repo(
                        &self.effective_profile(),
                        self.repo_config_path(),
                    )?,
                    &mounts,
                )?)
            } else {
                None
            };
            let env_info = execution
                .and_then(|execution| execution.inputs.docker_env.as_ref())
                .or(fallback_environment.as_ref())
                .context("prepared sandbox environment is missing")?;
            let fallback_cwd = execution.is_none().then(|| self.container_workdir());
            let container_cwd = execution
                .and_then(|execution| execution.inputs.cwd.to_str())
                .or(fallback_cwd.as_deref())
                .context("sandbox cwd is not UTF-8")?;
            let launch_context = &self.sandbox_launch_context(
                agent,
                execution,
                runtime,
                container,
                env_info,
                container_cwd,
            );
            let fork_mints_child =
                prepared_fork_mints_child(agent, &self.resume_intent, launch_context);
            let fork_child_capturable =
                agent.is_some_and(|agent| agent.captures_minted_child_in(true));
            let yolo = self
                .is_yolo_mode()
                .then(|| agent.and_then(|agent| resolved_yolo(agent, launch_context)))
                .flatten();

            let omp_capture_plan = execution
                .and_then(|execution| execution.omp.as_ref())
                .and_then(|context| {
                    self.resolve_omp_capture_plan(
                        context,
                        snapshot.map(|snapshot| snapshot.runtime.kind),
                    )
                });

            // The guard is about the text the user or declaration wrote, before
            // AoE renders and pins it: quoting AoE adds for a model value or a
            // program path is not a shell construct.
            let supplied = self.launch_base_command(self.launch_command_from(selected_command));
            let guarded = appended_flag_invocation(&supplied, &self.extra_args);
            let launch_cmd =
                self.freeze_native_invocation(supplied.clone(), execution, None, launch_context)?;
            let extra_args = self.launch_extra_args(selected_command);
            let base_cmd = if extra_args.is_empty() {
                launch_cmd
            } else if self.command.is_empty() {
                // Default agent binary: quote a shell-active --model/-m value
                // the same way the host launch path does (build_host_command).
                // A custom command override is the user's own argv, so it is
                // left untouched, matching that path's scoping.
                format!(
                    "{} {}",
                    launch_cmd,
                    crate::session::config::quote_model_value_in_args(&extra_args)
                )
            } else {
                format!("{} {}", launch_cmd, extra_args)
            };
            let mut tool_cmd = if self.is_yolo_mode() {
                match yolo {
                    Some(crate::agents::YoloMode::CliFlag(flag)) => {
                        refuse_shell_consumed_argument(&guarded, "mode flag")?;
                        format!("{} {}", base_cmd, flag)
                    }
                    Some(crate::agents::YoloMode::EnvVar(..))
                    | Some(crate::agents::YoloMode::AlwaysYolo)
                    | Some(crate::agents::YoloMode::EitherGeneration { .. })
                    | None => base_cmd,
                }
            } else {
                base_cmd
            };
            if let Some(instruction) = self
                .sandbox_info
                .as_ref()
                .and_then(|s| s.custom_instruction.as_ref())
                .filter(|s| !s.is_empty())
            {
                if let Some(flag_template) = agent.and_then(|a| a.instruction_flag) {
                    refuse_shell_consumed_argument(&guarded, "instruction flag")?;
                    let escaped = shell_escape(instruction);
                    let flag = flag_template.replace("{}", &escaped);
                    tool_cmd = format!("{} {}", tool_cmd, flag);
                }
            }

            let extension_backend = agent
                .and_then(|agent| agent.session_support.as_ref())
                .and_then(|support| support.capture.as_ref())
                .map(|capture| capture.backend);

            let extension_configured = identity_extension.is_some();
            self.pi_extension_launched = extension_configured
                && extension_backend == Some(crate::agents::SessionCaptureBackend::Pi);
            if let Some((ref flag, _)) = identity_extension {
                tool_cmd.push_str(flag);
            }
            let is_existing = self.apply_session_flags_in(
                stores,
                &mut tool_cmd,
                agent,
                execution,
                launch_context,
                expected,
            )?;
            if let Some(crate::agents::YoloMode::EnvVar(key, value)) = yolo {
                tool_cmd = format_env_var_prefix(key, value, &tool_cmd);
            }
            apply_agent_launch_env(&mut tool_cmd, agent);

            let env_part = format!("{} ", env_info.docker_args);
            let exec_command = |cmd: &str, interactive: bool| {
                runtime.exec_shell_command(container, Some(&env_part), cmd, interactive)
            };
            let prime_runtime = execution
                .and_then(|execution| prime_runtime_for_capture(execution.capture.as_ref()));
            let tool_cmd = match prime_runtime {
                Some(runtime) => format!(
                    "env TMPDIR={} {}",
                    shell_escape(&runtime.directory.to_string_lossy()),
                    runtime.recorded_launch_command(&tool_cmd, false)
                ),
                None => tool_cmd,
            };

            let raw_command = exec_command(
                &wrap_native_container_command(&tool_cmd, execution, container_cwd)?,
                true,
            );
            let daemon_command = prime_runtime
                .map(|runtime| {
                    let daemon = format!(
                        "env TMPDIR={} {} --mode daemon --daemon-socket {}",
                        shell_escape(&runtime.directory.to_string_lossy()),
                        shell_escape(&runtime.program.to_string_lossy()),
                        shell_escape(&runtime.socket().to_string_lossy())
                    );
                    let daemon = runtime.recorded_launch_command(&daemon, true);
                    wrap_native_container_command(&daemon, execution, container_cwd)
                        .map(|command| exec_command(&command, false))
                })
                .transpose()?;
            let raw_command = wrap_prime_launch(
                &raw_command,
                execution,
                daemon_command.as_deref(),
                !env_info.env.is_empty(),
            )?;
            let launch_command = if let Some(plan) = omp_capture_plan.as_ref() {
                let marked_tool_cmd = wrap_omp_launch(&tool_cmd, plan);
                let marked_command = exec_command(
                    &wrap_native_container_command(&marked_tool_cmd, execution, container_cwd)?,
                    true,
                );
                gate_omp_launch(&raw_command, &marked_command, plan)
            } else {
                raw_command
            };
            let runtime_cwd = runtime.cwd.to_str().context("runtime cwd is not UTF-8")?;
            let runtime_routing = runtime.routing.as_slice();
            let wrapped =
                wrap_command_ignore_suspend(&launch_command, runtime_cwd, runtime_routing, &[]);
            LaunchCommandParts {
                command: Some(wrapped),
                is_existing,
                omp_capture_plan,
                fork_mints_child,
                fork_child_capturable,
                launch_env: LaunchEnvironment {
                    pane: Vec::new(),
                    container: fallback_environment
                        .map(|environment| environment.env)
                        .unwrap_or_default(),
                },
                sandbox_launch: self.record_sandbox_launch(
                    &launch_id,
                    fallback_runtime.as_ref(),
                    fallback_container_name.as_deref(),
                ),
                launch_id,
                unresolved_launch: None,
                launch_declaration: None,
            }
        } else {
            let mut result = self.build_host_command_in(
                stores,
                agent,
                execution,
                unpinned,
                expected,
                selected_command,
            )?;
            result.launch_env.pane = if execution.is_none() {
                crate::session::environment::resolve_host_environment_pairs(
                    &self.resolved_host_environment(),
                )
                .into_iter()
                .map(|(key, value)| tmux::PaneEnvMutation::set(key, value))
                .collect()
            } else {
                Vec::new()
            };
            result
        };
        Ok(parts)
    }

    /// Build the tmux command for a host session after all launch hooks have
    /// completed.
    #[cfg(test)]
    fn build_host_command(
        &mut self,
        agent: Option<&crate::agents::AgentDef>,
        execution: Option<&super::execution::NativeExecution>,
        expected: &mut ConversationState,
    ) -> Result<LaunchCommandParts> {
        let file_watch = crate::file_watch::FileWatchService::noop();
        self.build_host_command_in(
            CaptureStorage::Profiles(&file_watch),
            agent,
            execution,
            None,
            expected,
            None,
        )
    }

    fn build_host_command_in(
        &mut self,
        stores: CaptureStorage<'_>,
        agent: Option<&crate::agents::AgentDef>,
        execution: Option<&super::execution::NativeExecution>,
        unpinned: Option<&UnpinnedCodexLaunch>,
        expected: &mut ConversationState,
        selected_command: Option<&str>,
    ) -> Result<LaunchCommandParts> {
        let fallback_identity = execution
            .is_none()
            .then(|| self.identity_extension_launch())
            .flatten();
        let identity_extension = execution
            .and_then(|execution| execution.inputs.identity_extension.as_ref())
            .or(fallback_identity.as_ref());
        self.build_host_command_with_identity_extension_in(
            stores,
            agent,
            identity_extension,
            execution,
            unpinned,
            expected,
            selected_command,
        )
    }

    #[cfg(test)]
    fn build_host_command_with_identity_extension(
        &mut self,
        agent: Option<&crate::agents::AgentDef>,
        identity_extension: Option<&(String, String)>,
        execution: Option<&super::execution::NativeExecution>,
        expected: &mut ConversationState,
    ) -> Result<LaunchCommandParts> {
        let file_watch = crate::file_watch::FileWatchService::noop();
        self.build_host_command_with_identity_extension_in(
            CaptureStorage::Profiles(&file_watch),
            agent,
            identity_extension,
            execution,
            None,
            expected,
            None,
        )
    }

    /// The host launch's declared `launch.env`, rendered for one launch.
    pub(super) fn render_host_launch_env(
        &self,
        agent: Option<&crate::agents::AgentDef>,
        launch_id: &str,
        cwd: &Path,
    ) -> Result<Vec<(String, String)>> {
        render_declared_launch_env(agent, |name| match name {
            "cwd" => cwd.to_str().map(str::to_owned),
            "home" => super::hooks::host_home(&self.resolved_host_environment())
                .and_then(|home| home.to_str().map(str::to_owned)),
            "instance_dir" => crate::hooks::ensure_instance_dir_path(&self.id)
                .ok()
                .and_then(|dir| dir.to_str().map(str::to_owned)),
            "instance_id" => Some(self.id.clone()),
            "launch_id" => Some(launch_id.to_owned()),
            _ => None,
        })
    }

    /// The host launch's declared `launch.env` as `KEY='value' ` assignments.
    /// Keys the frozen `routing` exports are dropped: the snapshot is
    /// authoritative. Without an execution `launch_id` is not exported as the
    /// session source.
    fn host_declared_launch_env_prefix(
        &self,
        agent: Option<&crate::agents::AgentDef>,
        execution: Option<&super::execution::NativeExecution>,
        launch_id: &str,
        routing: &[(String, Option<String>)],
    ) -> Result<String> {
        let cwd = execution.map_or_else(
            || crate::session::capture::canonicalize_or_raw(&self.project_path),
            |execution| execution.inputs.cwd.clone(),
        );
        let declared = self.render_host_launch_env(agent, launch_id, &cwd)?;
        let mut prefix = String::new();
        for (key, value) in &declared {
            if !routing.iter().any(|(routed, _)| routed == key) {
                prefix.push_str(&format!("{key}={} ", shell_escape(value)));
            }
        }
        Ok(prefix)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Host launch assembly uses the selected agent, execution, identity, and capture state separately"
    )]
    fn build_host_command_with_identity_extension_in(
        &mut self,
        stores: CaptureStorage<'_>,
        agent: Option<&crate::agents::AgentDef>,
        identity_extension: Option<&(String, String)>,
        execution: Option<&super::execution::NativeExecution>,
        unpinned: Option<&UnpinnedCodexLaunch>,
        expected: &mut ConversationState,
        selected_command: Option<&str>,
    ) -> Result<LaunchCommandParts> {
        let routing = execution
            .map(|execution| execution.routing.as_slice())
            .or(unpinned.map(|unpinned| unpinned.routing.as_slice()))
            .unwrap_or_default();
        let host_command = agent
            .filter(|agent| agent.spans_agent_generations)
            .and_then(|agent| self.host_agent_command(agent, execution));
        let launch_context =
            &super::execution::AgentLaunchContext::host(agent, host_command.as_ref());
        let fork_mints_child =
            prepared_fork_mints_child(agent, &self.resume_intent, launch_context);
        let fork_child_capturable =
            agent.is_some_and(|agent| agent.captures_minted_child_in(false));
        let yolo = self
            .is_yolo_mode()
            .then(|| {
                agent
                    .filter(|_| host_command.is_none())
                    .and_then(|agent| resolved_yolo(agent, launch_context))
            })
            .flatten();
        let omp_capture_plan = execution
            .and_then(|execution| execution.omp.as_ref())
            .and_then(|context| self.resolve_omp_capture_plan(context, None));

        let fallback_profile;
        let profile = if let Some(execution) = execution {
            execution.inputs.profile.as_str()
        } else {
            fallback_profile = self.effective_profile();
            &fallback_profile
        };
        let tool_command = match selected_command {
            Some(command) if self.command.is_empty() => std::borrow::Cow::Borrowed(command),
            _ => self.get_tool_command(),
        };
        let program = parse_launch_command(&tool_command).and_then(|parsed| {
            parsed.words.first().and_then(|word| {
                Path::new(word)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
        });
        let mut env_prefix = self.with_hook_agent(|this, agent| {
            host_launch_env_prefix(profile, &this.id, agent, program.as_deref())
        });
        let launch_id = launch_id_of(execution);
        env_prefix.push_str(
            &self.host_declared_launch_env_prefix(agent, execution, &launch_id, routing)?,
        );
        // The publisher is pane-scoped, including for safe Default wrappers.
        self.pi_extension_launched = false;
        if let Some((_, ref env)) = identity_extension {
            env_prefix.push_str(env);
            self.pi_extension_launched = true;
        }
        let env_prefix = env_prefix;

        if self.command.is_empty() {
            match agent {
                Some(_) => {
                    // A blank stored command can still select an approved
                    // declaration whose command carries an assignment and fixed
                    // arguments; the binary alone would drop them.
                    let supplied =
                        self.launch_base_command(self.launch_command_from(selected_command));
                    let guarded = appended_flag_invocation(&supplied, &self.extra_args);
                    let mut cmd = self.freeze_native_invocation(
                        supplied.clone(),
                        execution,
                        unpinned,
                        launch_context,
                    )?;
                    if let Some((ref flag, _)) = identity_extension {
                        cmd.push_str(flag);
                    }
                    let extra_args = self.launch_extra_args(selected_command);
                    if !extra_args.is_empty() {
                        // A model id carrying shell metacharacters (a
                        // context-window suffix such as `[1m]`) would abort the
                        // launch line before the agent starts.
                        cmd = format!(
                            "{} {}",
                            cmd,
                            crate::session::config::quote_model_value_in_args(&extra_args)
                        );
                    }
                    if host_command.is_none() {
                        if let Some(yolo) = yolo {
                            apply_yolo_mode(&mut cmd, yolo, false, &guarded)?;
                        }
                    }
                    let is_existing = self.apply_session_flags_in(
                        stores,
                        &mut cmd,
                        agent,
                        execution,
                        launch_context,
                        expected,
                    )?;
                    let defer_yolo = self.is_yolo_mode()
                        && host_command.is_some()
                        && execution.is_none()
                        && self.agent_session_id.is_none();
                    if let Some(snapshot) = host_command.as_ref() {
                        if execution.is_none() {
                            pin_host_program(&mut cmd, snapshot)?;
                        }
                        if !defer_yolo && self.is_yolo_mode() {
                            if let Some(yolo) =
                                agent.and_then(|agent| resolved_yolo(agent, launch_context))
                            {
                                apply_yolo_mode(&mut cmd, yolo, false, &guarded)?;
                            }
                        }
                    }
                    apply_first_launch_agent_name(&mut cmd, agent, self, execution, is_existing);
                    apply_no_daemon_flag(&mut cmd, agent, self, execution, unpinned);
                    apply_agent_launch_env(&mut cmd, agent);
                    let raw_command = format!(
                        "{}{}",
                        env_prefix,
                        wrap_prime_launch(&cmd, execution, None, false)?
                    );
                    let command = if let Some(plan) = omp_capture_plan.as_ref() {
                        let marked_command = wrap_omp_host_launch(&env_prefix, &cmd, plan);
                        gate_omp_launch(&raw_command, &marked_command, plan)
                    } else {
                        raw_command
                    };
                    Ok(LaunchCommandParts {
                        command: if let Some(snapshot) = host_command
                            .as_ref()
                            .filter(|_| execution.is_some() || self.agent_session_id.is_some())
                        {
                            Some(wrap_bound_opencode_command(
                                &command,
                                &self.project_path,
                                snapshot,
                            )?)
                        } else if defer_yolo {
                            let overrides =
                                crate::session::environment::resolve_host_environment_pairs(
                                    &self.resolved_host_environment(),
                                );
                            Some(wrap_unbound_opencode_yolo_command(
                                &command,
                                &self.project_path,
                                &overrides,
                                agent,
                            )?)
                        } else {
                            Some(wrap_command_ignore_suspend(
                                &command,
                                &self.project_path,
                                routing,
                                execution
                                    .map_or(&[], |execution| execution.case_insensitive_routing),
                            ))
                        },
                        is_existing,
                        omp_capture_plan,
                        fork_mints_child,
                        fork_child_capturable,
                        launch_env: LaunchEnvironment::default(),
                        launch_id,
                        sandbox_launch: None,
                        unresolved_launch: None,
                        launch_declaration: None,
                    })
                }
                None => Ok(LaunchCommandParts {
                    command: None,
                    is_existing: false,
                    omp_capture_plan,
                    fork_mints_child,
                    fork_child_capturable,
                    launch_env: LaunchEnvironment::default(),
                    launch_id,
                    sandbox_launch: None,
                    unresolved_launch: None,
                    launch_declaration: None,
                }),
            }
        } else {
            let supplied = self.launch_base_command(self.command.clone());
            let guarded = appended_flag_invocation(&supplied, &self.extra_args);
            let mut cmd = self.freeze_native_invocation(
                supplied.clone(),
                execution,
                unpinned,
                launch_context,
            )?;
            if let Some((ref flag, _)) = identity_extension {
                cmd.push_str(flag);
            }
            let extra_args = self.launch_extra_args(selected_command);
            if !extra_args.is_empty() {
                cmd = format!("{} {}", cmd, extra_args);
            }
            if host_command.is_none() {
                if let Some(yolo) = yolo {
                    apply_yolo_mode(&mut cmd, yolo, false, &guarded)?;
                }
            }
            let is_existing = self.apply_session_flags_in(
                stores,
                &mut cmd,
                agent,
                execution,
                launch_context,
                expected,
            )?;
            let defer_yolo = self.is_yolo_mode()
                && host_command.is_some()
                && execution.is_none()
                && self.agent_session_id.is_none();
            if let Some(snapshot) = host_command.as_ref() {
                if execution.is_none() {
                    pin_host_program(&mut cmd, snapshot)?;
                }
                if !defer_yolo && self.is_yolo_mode() {
                    if let Some(yolo) = agent.and_then(|agent| resolved_yolo(agent, launch_context))
                    {
                        apply_yolo_mode(&mut cmd, yolo, false, &guarded)?;
                    }
                }
            }
            apply_first_launch_agent_name(&mut cmd, agent, self, execution, is_existing);
            apply_no_daemon_flag(&mut cmd, agent, self, execution, unpinned);
            apply_agent_launch_env(&mut cmd, agent);
            let raw_command = format!(
                "{}{}",
                env_prefix,
                wrap_prime_launch(&cmd, execution, None, false)?
            );
            let command = if let Some(plan) = omp_capture_plan.as_ref() {
                let marked_command = wrap_omp_host_launch(&env_prefix, &cmd, plan);
                gate_omp_launch(&raw_command, &marked_command, plan)
            } else {
                raw_command
            };
            Ok(LaunchCommandParts {
                command: if let Some(snapshot) = host_command
                    .as_ref()
                    .filter(|_| execution.is_some() || self.agent_session_id.is_some())
                {
                    Some(wrap_bound_opencode_command(
                        &command,
                        &self.project_path,
                        snapshot,
                    )?)
                } else if defer_yolo {
                    let overrides = crate::session::environment::resolve_host_environment_pairs(
                        &self.resolved_host_environment(),
                    );
                    Some(wrap_unbound_opencode_yolo_command(
                        &command,
                        &self.project_path,
                        &overrides,
                        agent,
                    )?)
                } else {
                    Some(wrap_command_ignore_suspend(
                        &command,
                        &self.project_path,
                        routing,
                        execution.map_or(&[], |execution| execution.case_insensitive_routing),
                    ))
                },
                is_existing,
                omp_capture_plan,
                fork_mints_child,
                fork_child_capturable,
                launch_env: LaunchEnvironment::default(),
                launch_id,
                sandbox_launch: None,
                unresolved_launch: None,
                launch_declaration: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentGeneration;
    use crate::session::instance::test_helpers::*;

    /// The mode flag is argv for the agent, so a shell-consumed supplied command
    /// must be refused. AoE's own rendering quotes a resolved program path, and
    /// that quoting is not the user's: it must not trip the refusal.
    #[test]
    fn the_mode_flag_guards_the_supplied_command_not_the_rendered_one() {
        let mut rendered = "'/tmp/bin=tag/opencode' --standalone".to_owned();
        apply_yolo_mode(
            &mut rendered,
            &crate::agents::YoloMode::CliFlag("--yolo"),
            false,
            "opencode",
        )
        .expect("a rendered program path must not read as shell syntax");
        assert_eq!(rendered, "'/tmp/bin=tag/opencode' --standalone --yolo");

        let mut plain = "opencode".to_owned();
        let error = apply_yolo_mode(
            &mut plain,
            &crate::agents::YoloMode::CliFlag("--yolo"),
            false,
            "opencode | tee log",
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("mode flag would reach the shell"),
            "{error}"
        );
        assert_eq!(plain, "opencode", "a refused flag must not be appended");
    }

    /// An appended argument is argv for the agent unless the shell would route it
    /// somewhere else. Quoting, `~` and `$HOME` name the agent, so they are not
    /// refused; an operator, comment or substitution is, and the refusal names it.
    #[test]
    fn an_appended_argument_is_refused_only_where_the_shell_would_take_it() {
        for command in [
            "helper --verbose",
            "TOKEN=local helper",
            "~/bin/helper",
            "$HOME/bin/helper",
            "/opt/my tools/helper",
            "'/opt/my tools/helper'",
            "helper --model 'opus[1m]'",
            "/opt/proj#1/bin/helper",
        ] {
            assert_eq!(shell_consumed_by(command), None, "{command}");
        }
        for (command, construct) in [
            ("helper | tee /tmp/helper.log", "a pipe"),
            ("helper; echo done", "a second command"),
            ("helper && echo done", "a chained command"),
            ("helper &", "a chained command"),
            ("helper > /tmp/helper.log", "a redirection"),
            ("helper < /tmp/input", "a redirection"),
            ("helper # trailing", "a comment"),
            ("$(which helper)", "a subshell"),
            ("`which helper`", "a command substitution"),
            ("helper\necho done", "a line break"),
        ] {
            let found = shell_consumed_by(command).unwrap_or_else(|| panic!("{command}"));
            assert!(
                found.contains(construct),
                "{command} reports {found}, expected {construct}"
            );
        }
        let error = refuse_shell_consumed_argument("helper | tee log", "mode flag").unwrap_err();
        assert!(
            error.to_string().contains("contains a pipe (`|`)"),
            "{error}"
        );
        refuse_shell_consumed_argument("~/bin/helper", "mode flag").unwrap();
        let supplied = "helper | tee log".to_owned();
        let mut rendered = supplied.clone();
        apply_yolo_mode(
            &mut rendered,
            &crate::agents::YoloMode::CliFlag("--yolo"),
            false,
            &supplied,
        )
        .unwrap_err();
        assert_eq!(
            rendered, supplied,
            "a refused mode flag must not be appended"
        );
    }

    #[test]
    fn parses_assignments_and_quoted_executable_for_resume() {
        let command = "TOKEN='a b' PATH=/bin '/opt/my tools/omp' --verbose";
        let parsed = parse_launch_command(command).unwrap();
        assert_eq!(
            parsed.assignments,
            [
                ("TOKEN".into(), "a b".into()),
                ("PATH".into(), "/bin".into())
            ]
        );
        assert_eq!(parsed.words, ["/opt/my tools/omp", "--verbose"]);
        let mut resumed = command.to_string();
        splice_subcommand_or_append(&mut resumed, "resume", Some(parsed.executable_end));
        assert_eq!(
            resumed,
            "TOKEN='a b' PATH=/bin '/opt/my tools/omp' resume --verbose"
        );
        let quoted = parse_launch_command("'TOKEN=value' omp").unwrap();
        assert!(quoted.assignments.is_empty());
        assert_eq!(quoted.words[0], "TOKEN=value");
        assert!(parse_launch_command("TOKEN=value").is_none());
    }

    #[test]
    fn pinned_host_program_preserves_assignment_environment() {
        let mut command = "AOE_PREFIX_TEST='a b' opencode".to_owned();
        pin_host_program(&mut command, &std::process::Command::new("/usr/bin/env")).unwrap();
        let output = std::process::Command::new("sh")
            .args(["-c", &command])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .any(|line| line == "AOE_PREFIX_TEST=a b"));
    }
    use crate::session::test_support::EnvGuard;

    fn host_command(inst: &mut Instance) -> String {
        let agent = crate::agents::get_agent(&inst.tool);
        inst.build_host_command(agent, None, &mut inst.conversation_state())
            .unwrap()
            .command
            .unwrap()
    }

    fn attested_host_command(inst: &mut Instance) -> String {
        let agent = crate::agents::get_agent(&inst.tool);
        let execution = inst.resolve_native_execution(None).ok();
        inst.build_host_command(agent, execution.as_ref(), &mut inst.conversation_state())
            .unwrap()
            .command
            .unwrap()
    }

    fn owned_codex_namespace(home: &std::path::Path) -> EnvGuard {
        let store = home.join(".codex");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("auth.json"), r#"{"OPENAI_API_KEY":"test"}"#).unwrap();
        EnvGuard::set(&[("CODEX_HOME", &store), ("CODEX_SQLITE_HOME", &store)])
    }

    const CLAUDE_HELP_WITH_NAME: &str = "  -n, --name <name>  Set a display name";

    /// A `claude` on PATH whose `--help` prints `help` and leaves a mark in `probed`.
    fn install_claude_help_stub(
        root: &std::path::Path,
        help: &str,
        probed: &std::path::Path,
    ) -> crate::session::test_support::EnvGuard {
        crate::agents::forget_agent_help_for_test();
        crate::session::test_support::install_login_shell_path_command(
            root,
            "claude",
            &format!(
                "#!/bin/sh\ncase \"$1\" in --help) : > {}; printf '%s\\n' {};; esac\nexit 0\n",
                shell_escape(probed.to_str().unwrap()),
                shell_escape(help),
            ),
        )
    }

    fn set_name_agent_session(inst: &Instance, on: bool) {
        let mut config = crate::session::config::profile_config::ProfileConfig::default();
        config.overrides.insert(
            "session".to_string(),
            serde_json::json!({ "name_agent_session": on }),
        );
        crate::session::config::profile_config::save_profile_config(
            &inst.effective_profile(),
            &config,
        )
        .unwrap();
    }

    // The sidecar env var has to survive into the docker argv; no CI container would catch it.
    #[test]
    #[serial_test::serial]
    fn sandboxed_pi_publishes_through_env_without_a_command_line_extension() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp_home.path());
        let project = temp_home.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let mut inst = tool_instance("pi", project.to_str().unwrap());
        let mut sandbox = test_sandbox("aoe-pi-argv", Some("/workspace"));
        sandbox.extra_env = Some(vec![
            "PI_CODING_AGENT_SESSION_DIR=/root/.pi/agent/sessions".to_string()
        ]);
        inst.sandbox_info = Some(sandbox);
        admit_sandbox_fixture(&inst);
        let config = inst.build_container_config_for_test().unwrap();
        let _transport =
            install_container_transport(temp_home.path(), "aoe-pi-argv", &config.volumes);
        std::fs::copy(
            temp_home.path().join("native-bin/prime-agent"),
            temp_home.path().join("native-bin/pi"),
        )
        .unwrap();
        let sidecar = format!(
            "AOE_SESSION_ID_FILE={}/{}/session_id",
            crate::session::config::container_config::PI_SIDECAR_DIR_IN_CONTAINER,
            inst.id
        );

        let execution = inst.resolve_native_execution(None).unwrap();
        let docker_env = execution.inputs.docker_env.as_ref().unwrap();
        let value = |key| {
            docker_env
                .env
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(
            value("AOE_SESSION_ID_FILE"),
            Some(sidecar.split_once('=').unwrap().1)
        );

        let parts = inst
            .build_launch_command(Some(&execution), &mut inst.conversation_state())
            .expect("a sandboxed launch line");
        let cmd = parts.command.expect("a command");
        assert!(cmd.contains("--env-file"), "{cmd}");
        assert!(!cmd.contains("aoe-session-id.js"), "{cmd}");
    }

    #[test]
    #[serial_test::serial]
    fn pi_extension_is_injected_only_into_a_direct_pi_launch() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());

        let mut alias = Instance::new("pi alias", "/tmp/pi-alias-launch");
        alias.tool = "company-pi".to_string();
        alias.detect_as = "pi".to_string();
        alias.command = "pi".to_string();
        let agent = alias.resolved_agent();
        let identity_extension = (
            " -e '/tmp/pi-aoe-session-id.js'".to_string(),
            "AOE_SESSION_ID_FILE='/tmp/pi-session-id' ".to_string(),
        );
        let parts = alias
            .build_host_command_with_identity_extension(
                agent,
                Some(&identity_extension),
                None,
                &mut alias.conversation_state(),
            )
            .unwrap();
        let command = parts.command.unwrap();
        assert!(command.contains(" -e "), "{command}");
        assert!(command.contains("AOE_SESSION_ID_FILE="));
        assert!(alias.pi_extension_launched);

        let mut wrapper = Instance::new("pi alias wrapper", "/tmp/pi-alias-wrapper");
        wrapper.tool = "company-pi".to_string();
        wrapper.detect_as = "pi".to_string();
        wrapper.command = "echo not-pi".to_string();
        assert!(wrapper.identity_extension_launch().is_none());
        let agent = wrapper.resolved_agent();
        let command = wrapper
            .build_host_command(agent, None, &mut wrapper.conversation_state())
            .unwrap()
            .command
            .unwrap();
        assert!(!command.contains("pi-aoe-session-id.js"));
        assert!(!command.contains("AOE_SESSION_ID_FILE="));
        assert!(!wrapper.pi_extension_launched);

        let mut terminated = tool_instance("pi", "/tmp/pi-terminator");
        terminated.extra_args = "--".to_string();
        let command = host_command(&mut terminated);
        assert!(!command.contains(" -e "), "extension follows --: {command}");
        assert!(!terminated.pi_extension_launched);
    }

    #[test]
    #[serial_test::serial(shell_env)]
    fn wrap_command_runs_a_descriptor_script_login_only_for_posix_shells() {
        for (shell, prefix) in [
            ("/bin/bash", ""),
            ("/bin/zsh", "'/bin/zsh' -l /dev/fd/3 "),
            // fish and nu PATH setup is not in bash login files.
            ("/usr/bin/fish", "'bash' /dev/fd/3 "),
            ("/usr/bin/nu", "'bash' /dev/fd/3 "),
        ] {
            let _shell = EnvGuard::set(&[("SHELL", shell)]);
            let wrapped = wrap_command_ignore_suspend("claude", "/tmp/proj", &[], &[]);
            assert!(wrapped.starts_with(prefix), "{shell}: {wrapped}");
            assert!(wrapped.contains("/dev/fd/3 3<<'AOE_LAUNCH_BODY'"));
            assert!(wrapped.contains("\nstty susp undef\nexec env claude\n"));
            assert!(!wrapped.contains(" -c "));
        }
    }

    /// Login shell rc files can `cd` after tmux set the pane cwd, so the script re-enters it.
    #[test]
    fn wrap_command_reasserts_working_dir_after_login_shell() {
        let _lock = EnvGuard::read_lock();
        let Ok(bash) = which::which("bash") else {
            eprintln!("skipping: bash not found on PATH");
            return;
        };
        let _shell = EnvGuard::set(&[("SHELL", &bash)]);
        let temp = tempfile::tempdir().unwrap();
        let working_dir = temp.path().join("some project's dir");
        std::fs::create_dir(&working_dir).unwrap();
        let wrapped = wrap_command_ignore_suspend("pwd", working_dir.to_str().unwrap(), &[], &[]);
        assert!(wrapped.contains("3<<'AOE_LAUNCH_BODY'\ncd "), "{wrapped}");
        assert!(wrapped.contains("|| exit 1\nstty susp undef"), "{wrapped}");
        let output = std::process::Command::new(&bash)
            .args(["-c", &wrapped])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let printed = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            std::path::Path::new(printed.trim()).canonicalize().unwrap(),
            working_dir.canonicalize().unwrap(),
        );
    }

    #[test]
    fn resume_and_fork_flags_per_agent() {
        let sid = "019342ab-1234-7def-8901-abcdef012345";
        for (tool, existing, expected) in [
            ("claude", true, format!("--resume {sid}")),
            ("claude", false, format!("--session-id {sid}")),
            ("opencode", true, format!("--session {sid}")),
            ("opencode", false, format!("--session {sid}")),
            ("vibe", true, format!("--resume {sid}")),
            ("copilot", true, format!("--session-id {sid}")),
            ("pi", true, format!("--session {sid}")),
            ("pi", false, format!("--session-id {sid}")),
            ("mistral", false, String::new()),
        ] {
            assert_eq!(
                build_resume_flags(crate::agents::get_agent(tool), sid, existing),
                expected,
                "{tool}/{existing}"
            );
        }
        assert_eq!(
            build_resume_flags(crate::agents::get_agent("claude"), "$(rm -rf /)", true),
            ""
        );
        assert_eq!(
            build_resume_flags(
                crate::agents::get_agent("opencode"),
                "id; echo pwned",
                false
            ),
            ""
        );

        for (tool, parent, child, generation, expected) in [
            (
                "codex",
                "parent-id",
                "ignored-child",
                AgentGeneration::Current,
                "fork parent-id",
            ),
            // OpenCode 2.x mints the child in its store before the launch, so no
            // fork flag reaches the command line.
            (
                "opencode",
                "parent-id",
                "ignored-child",
                AgentGeneration::Current,
                "",
            ),
            // 1.x has no fork endpoint under /api, so it keeps the root flag.
            (
                "opencode",
                "parent-id",
                "ignored-child",
                AgentGeneration::Legacy,
                "--session parent-id --fork",
            ),
            ("cursor", "parent", "child", AgentGeneration::Current, ""),
            (
                "claude",
                "$(rm -rf /)",
                "child",
                AgentGeneration::Current,
                "",
            ),
            (
                "claude",
                "parent",
                "; echo pwned",
                AgentGeneration::Current,
                "",
            ),
            (
                "pi",
                "parent-id",
                "child-id",
                AgentGeneration::Current,
                "--fork parent-id --session-id child-id",
            ),
            ("pi", "$(rm -rf /)", "child", AgentGeneration::Current, ""),
            ("pi", "parent", "; echo pwned", AgentGeneration::Current, ""),
            (
                "prime-agent",
                "parent-id",
                "ignored-child",
                AgentGeneration::Current,
                "--fork parent-id",
            ),
            (
                "prime-agent",
                "$(rm -rf /)",
                "child",
                AgentGeneration::Current,
                "",
            ),
        ] {
            assert_eq!(
                build_fork_flags(
                    crate::agents::native_definition(tool).unwrap(),
                    parent,
                    child,
                    generation
                ),
                expected,
                "{tool}/{generation:?}"
            );
        }
    }

    #[test]
    fn pi_fork_refuses_an_unpinnable_launch() {
        let mut inst = tool_instance("pi", "/tmp/x");
        inst.agent_session_id = Some("child-5678".to_string());
        inst.resume_intent = ResumeIntent::Fork {
            from: "parent-1234".to_string(),
        };
        let mut cmd = "pi".to_string();
        let error = inst
            .apply_session_flags(
                &mut cmd,
                crate::agents::get_agent("pi"),
                None,
                &super::execution::AgentLaunchContext::host(
                    crate::agents::get_agent("pi"),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref(),
                ),
                &mut inst.conversation_state(),
            )
            .expect_err("an unpinnable Pi fork must be refused");
        assert!(error.to_string().contains("Pi fork needs"), "{error}");
        assert_eq!(cmd, "pi", "nothing may be appended to a refused launch");
    }

    #[test]
    fn host_command_applies_yolo_resume_and_launch_subcommand() {
        let mut codex = tool_instance("codex", "/tmp/test");
        codex.yolo_mode = true;
        let cmd = host_command(&mut codex);
        match crate::agents::get_agent("codex")
            .unwrap()
            .yolo
            .as_ref()
            .unwrap()
        {
            crate::agents::YoloMode::CliFlag(flag) => assert!(cmd.contains(flag)),
            crate::agents::YoloMode::EnvVar(key, _) => assert!(cmd.contains(key)),
            crate::agents::YoloMode::AlwaysYolo
            | crate::agents::YoloMode::EitherGeneration { .. } => {}
        }

        let mut claude = tool_instance("claude", "/tmp/test");
        claude.agent_session_id = Some("ses_abc123def456".to_string());
        let cmd = host_command(&mut claude);
        assert!(cmd.contains("ses_abc123def456"));
        assert!(cmd.contains("--session-id") || cmd.contains("--resume"));

        // Kiro must launch via `kiro-cli chat`, with yolo flags after the subcommand.
        let mut kiro = tool_instance("kiro", "/tmp/test");
        kiro.yolo_mode = true;
        let cmd = host_command(&mut kiro);
        let chat = cmd.find("kiro-cli chat").expect("chat subcommand present");
        assert!(cmd.find("--trust-all-tools").expect("yolo flag present") > chat);

        // A command override is verbatim: no injected subcommand.
        let mut custom = tool_instance("kiro", "/tmp/test");
        custom.command = "kiro-cli chat --trust-all-tools".to_string();
        assert_eq!(host_command(&mut custom).matches("chat").count(), 1);
    }

    /// The inlined permission object still reaches 1.x builds, where a bare
    /// double quote would end the shell assignment and let the object be
    /// word-split into the command.
    #[test]
    fn the_inlined_permission_object_is_quoted_for_the_legacy_generation() {
        let cmd = format_env_var_prefix("OPENCODE_PERMISSION", r#"{"*":"allow"}"#, "opencode");
        assert_eq!(cmd, r#"OPENCODE_PERMISSION='{"*":"allow"}' opencode"#);
        let wrapped = wrap_command_ignore_suspend(&cmd, "/tmp/proj", &[], &[]);
        assert!(wrapped.contains(r#"OPENCODE_PERMISSION='{"*":"allow"}' opencode"#));
    }

    #[test]
    #[serial_test::serial]
    fn unknown_opencode_routes_refuse_preparation_and_preserve_the_conversation() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let version_file = home.path().join("native-version");
        let help_file = home.path().join("native-help");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in --version) /bin/cat '{}';; --help) /bin/cat '{}';; esac\n",
            version_file.display(),
            help_file.display()
        );
        let _opencode = crate::session::test_support::install_login_shell_path_command(
            home.path(),
            "opencode",
            &script,
        );
        let project = home.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let database = home.path().join("opencode.db");
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch("CREATE TABLE session_v2 (id TEXT PRIMARY KEY, workspace_id TEXT, directory TEXT NOT NULL)").unwrap();
        let sid = "ses_0000000000000000000000000000abcd";
        db.execute(
            "INSERT INTO session_v2 VALUES (?1, NULL, ?2)",
            rusqlite::params![sid, project.to_str().unwrap()],
        )
        .unwrap();
        let profile = "unknown-opencode-route";
        write_profile_environment(profile, &format!("OPENCODE_DB={}", database.display()));
        for (version, schema_unattested, modes) in [
            (
                "2.0.24",
                false,
                &["fresh", "use", "fork", "default", "fallback"][..],
            ),
            ("2.0.27", true, &["use", "fork", "default"][..]),
            ("distro-build", true, &["use", "fork"][..]),
        ] {
            std::fs::write(
                &help_file,
                if schema_unattested {
                    "--auto approvals"
                } else {
                    ""
                },
            )
            .unwrap();
            for mode in modes {
                std::fs::write(&version_file, "2.0.24").unwrap();
                let mut inst = tool_instance("opencode", project.to_str().unwrap());
                inst.source_profile = profile.into();
                let binding = inst.asserted_resume_binding(sid, None).unwrap();
                if *mode == "use" {
                    inst.resume_intent = ResumeIntent::Use(sid.into());
                    inst.resume_binding = Some(binding);
                } else if *mode == "fork" {
                    inst.resume_intent = ResumeIntent::Fork { from: sid.into() };
                    inst.resume_binding = Some(binding);
                } else if *mode != "fresh" {
                    inst.set_agent_conversation(Some(sid.into()), Some(binding), None);
                }
                std::fs::write(&version_file, version).unwrap();
                let expected = inst.conversation_state();
                if *mode == "fallback" {
                    super::super::execution::FAIL_NEXT_NATIVE_RESOLUTION
                        .with(|fail| fail.set(true));
                }
                let error = inst
                    .prepare_launch_command(expected.clone())
                    .err()
                    .expect("unknown routing must refuse");
                assert_eq!(
                    error.is::<super::super::execution::UnattestedOpenCodeSchema>(),
                    schema_unattested,
                    "{version}:{mode}: {error:#}"
                );
                assert_eq!(
                    inst.conversation_state(),
                    expected,
                    "{version}:{mode}: refused launch changed its target"
                );
            }
        }
    }

    /// Records `entry` as the profile's environment, the way the documented
    /// `environment = [...]` grammar does.
    fn write_profile_environment(profile: &str, entry: &str) {
        let mut config = crate::session::config::profile_config::ProfileConfig::default();
        config
            .overrides
            .insert("environment".to_string(), serde_json::json!([entry]));
        crate::session::config::profile_config::save_profile_config(profile, &config).unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn default_known_target_attempts_moved_context_without_rebinding() {
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", root.path().to_str().unwrap()),
            ("CODEX_HOME", root.path().join("codex-a").to_str().unwrap()),
        ]);
        let _claude = crate::session::test_support::install_login_shell_path_command(
            root.path(),
            "claude",
            "#!/bin/sh\nexit 1\n",
        );
        let _codex = crate::session::test_support::install_login_shell_path_command(
            root.path(),
            "codex",
            "#!/bin/sh\nexit 1\n",
        );
        for name in ["codex-a", "codex-b"] {
            let home = root.path().join(name);
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"test"}"#).unwrap();
        }
        let sid = "11111111-2222-4333-8444-555555555555";
        for agent in ["claude", "codex"] {
            let before = root.path().join(format!("{agent}-before"));
            let after = root.path().join(format!("{agent}-after"));
            std::fs::create_dir_all(&before).unwrap();
            std::fs::create_dir_all(&after).unwrap();
            let mut inst = tool_instance(agent, before.to_str().unwrap());
            inst.command = agent.into();
            let asserted = inst.asserted_resume_binding(sid, None);
            if agent == "codex" && crate::process::HAS_CODEX_MANAGED_PREFERENCES {
                assert_eq!(
                    format!("{:#}", asserted.unwrap_err()),
                    "aoe session set-session-id cannot bind a Codex conversation in this context; clear it with set-session-id <session> \"\", restart, and run /resume <native-id> in Codex: Codex managed preferences cannot be attested by the local file contract"
                );
                continue;
            }
            let known = asserted.unwrap();
            inst.set_agent_conversation(Some(sid.into()), Some(known.clone()), None);
            if agent == "claude" {
                inst.project_path = after.to_str().unwrap().into();
            }
            let _changed = (agent == "codex").then(|| {
                crate::session::test_support::EnvGuard::set(&[(
                    "CODEX_HOME",
                    root.path().join("codex-b").to_str().unwrap(),
                )])
            });
            let prepared = inst
                .prepare_launch_command(inst.conversation_state())
                .unwrap();
            let flag = if agent == "codex" {
                "resume "
            } else {
                "--resume "
            };
            assert!(prepared.command.unwrap().contains(&format!("{flag}{sid}")));
            assert_eq!(inst.agent_session_binding.as_ref(), Some(&known));
            for intent in [
                ResumeIntent::Use(sid.into()),
                ResumeIntent::Fork { from: sid.into() },
            ] {
                inst.resume_intent = intent;
                inst.resume_binding = Some(known.clone());
                assert!(inst
                    .prepare_launch_command(inst.conversation_state())
                    .is_err());
            }
        }
    }

    /// Claude reads `$CLAUDE_CONFIG_DIR/.claude.json` whenever the variable is
    /// set, so a host launch into the default store must leave it unset (#4119).
    #[test]
    #[serial_test::serial]
    fn host_claude_exports_its_store_only_when_it_is_not_the_default() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _claude = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "claude",
            "#!/bin/sh\nexit 0\n",
        );
        let default = temp.path().join(".claude");
        let custom = temp.path().join("custom-claude");
        let sid = "11111111-1111-4111-8111-111111111111";
        let canonical = |path: &std::path::Path| {
            crate::session::capture::canonicalize_allowing_missing_leaf(path).unwrap()
        };
        for (exported, expected) in [
            (None, None),
            (Some(&default), Some(&default)),
            (Some(&custom), Some(&custom)),
        ] {
            let _env = match exported {
                Some(dir) => EnvGuard::set(&[("CLAUDE_CONFIG_DIR", dir)]),
                None => EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]),
            };
            let expected = expected.map(|path| canonical(path));
            let mut inst = Instance::new("claude-host-store", "/tmp");
            let routed = |inst: &Instance| {
                let execution = inst
                    .resolve_native_execution(inst.conversation_target())
                    .unwrap();
                let routed = execution
                    .routing
                    .iter()
                    .find(|(key, _)| key == "CLAUDE_CONFIG_DIR")
                    .map(|(_, value)| value.as_deref().map(|value| canonical(value.as_ref())))
                    .expect("Claude store is always routed");
                (routed, execution)
            };
            let (fresh, execution) = routed(&inst);
            assert_eq!(fresh, expected, "exported={exported:?}");
            let parts = inst
                .build_launch_command(Some(&execution), &mut inst.conversation_state())
                .unwrap();
            let command = parts.command.unwrap();
            assert_eq!(
                command.contains("unset CLAUDE_CONFIG_DIR"),
                expected.is_none(),
                "{command}"
            );

            // Resuming a conversation recorded in the default store keeps it unset, also from
            // a binding recorded before the export was, and that binding still validates.
            let mut asserted = inst.asserted_resume_binding(sid, None).unwrap();
            inst.resume_binding = Some(asserted.clone());
            inst.resume_intent = ResumeIntent::Use(sid.into());
            assert_eq!(routed(&inst).0, expected, "exported={exported:?}");
            asserted.execution.as_mut().unwrap().exported_default_store = None;
            inst.resume_binding = Some(asserted);
            let (legacy, execution) = routed(&inst);
            assert_eq!(legacy, expected, "legacy exported={exported:?}");
            inst.validate_conversation_target(&execution.binding, Some(sid))
                .unwrap();
        }
    }

    #[test]
    #[serial_test::serial]
    fn sandboxed_assertion_keeps_the_native_container_store() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let profile = "sandbox-asserted-store";
        super::super::test_helpers::declare_execution_aliases(
            profile,
            &[("claude", "claude")],
            temp.path(),
        );
        let mut inst = Instance::new("claude-sandbox", project.to_str().unwrap());
        inst.tool = "claude".into();
        inst.command = "claude".into();
        inst.source_profile = profile.into();
        inst.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "fixture".into(),
            container_name: "claude-sandbox".into(),
            extra_env: None,
            custom_instruction: None,
            container_workdir: Some("/workspace/project".into()),
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            workspace_root_identity: None,
            container_runtime: None,
        });
        let config = inst.build_container_config_for_test().unwrap();
        let _transport = super::super::test_helpers::install_container_transport(
            temp.path(),
            "claude-sandbox",
            &config.volumes,
        );
        std::fs::copy(
            temp.path().join("native-bin/prime-agent"),
            temp.path().join("native-bin/claude"),
        )
        .unwrap();
        let sid = "11111111-1111-4111-8111-111111111111";
        let execution = inst.resolve_native_execution(None).unwrap();
        let asserted = inst.asserted_resume_binding(sid, None).unwrap();
        inst.resume_intent = ResumeIntent::Use(sid.into());
        inst.resume_binding = Some(asserted);
        inst.prepare_launch_command(inst.conversation_state())
            .unwrap();
        let resumed = inst
            .resolve_native_execution(inst.conversation_target())
            .unwrap();
        inst.validate_conversation_target(&resumed.binding, Some(sid))
            .unwrap();
        assert_eq!(resumed.binding, execution.binding);
        assert_ne!(
            resumed.binding.stores[0],
            std::path::Path::new("/root/.claude")
        );
        assert_eq!(
            resumed
                .routing
                .iter()
                .find(|(key, _)| key == "CLAUDE_CONFIG_DIR")
                .unwrap()
                .1
                .as_deref(),
            Some("/root/.claude")
        );
        // A carried id resumes only when the container's store holds its transcript (#5960).
        let transcript = resumed.binding.stores[0]
            .join("projects")
            .join(crate::session::capture::encode_claude_project_path(
                "/workspace/project",
            ))
            .join(format!("{sid}.jsonl"));
        for (written, want, other) in [
            (false, "--session-id", "--resume"),
            (true, "--resume", "--session-id"),
        ] {
            if written {
                std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
                std::fs::write(&transcript, "").unwrap();
            }
            inst.resume_intent = ResumeIntent::Default;
            inst.resume_binding = None;
            inst.set_agent_conversation(
                Some(sid.into()),
                Some(crate::session::ConversationBinding::unknown(sid)),
                None,
            );
            let carried = inst
                .prepare_launch_command(inst.conversation_state())
                .unwrap();
            let command = carried.command.unwrap();
            assert!(
                command.contains(&format!("{want} {sid}")),
                "{written}: {command}"
            );
            assert!(
                !command.contains(&format!("{other} {sid}")),
                "{written}: only {want}: {command}"
            );
            assert_eq!(inst.agent_session_id.as_deref(), Some(sid), "{written}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn terminal_resume_needs_the_stored_binding_to_match_the_launch() {
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _config = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let _agent = crate::session::test_support::install_login_shell_path_command(
            root.path(),
            "claude",
            "#!/bin/sh\nexit 0\n",
        );
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let sid = "11111111-2222-4333-8444-555555555555";
        let mut inst = tool_instance("claude", project.to_str().unwrap());
        let execution = inst.resolve_native_execution(None).unwrap().binding;
        let bound = |execution: ExecutionBinding| ConversationBinding {
            session_id: sid.into(),
            execution: Some(execution),
            provenance: ConversationProvenance::Observed,
            transcript_path: None,
        };

        inst.set_agent_conversation(Some(sid.into()), Some(bound(execution.clone())), None);
        assert!(inst.terminal_resume_attested());

        let mut moved = execution;
        moved.cwd_filesystem = "elsewhere".into();
        inst.set_agent_conversation(Some(sid.into()), Some(bound(moved)), None);
        assert!(
            inst.resolve_launch_routing().is_ok(),
            "routing alone still resolves"
        );
        assert!(!inst.terminal_resume_attested());
    }

    #[test]
    #[serial_test::serial]
    fn managed_resume_refuses_unattestable_execution_without_changing_identity() {
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _omp_env = crate::session::test_support::EnvGuard::unset(
            &crate::session::capture::OMP_STORE_ENV_KEYS,
        );
        let codex_home = root.path().join("codex");
        std::fs::create_dir_all(&codex_home).unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", root.path().to_path_buf()),
            ("CODEX_HOME", codex_home),
        ]);
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let sid = "11111111-2222-4333-8444-555555555555";
        for tool in ["codex", "omp"] {
            let _agent = crate::session::test_support::install_login_shell_path_command(
                root.path(),
                tool,
                "#!/bin/sh\nexit 1\n",
            );
            for binding in [None, Some(ConversationBinding::unknown(sid))] {
                let mut inst = tool_instance(tool, project.to_str().unwrap());
                inst.set_agent_conversation(Some(sid.into()), binding, None);
                inst.omp_capture_generation = Some("original-generation".into());
                inst.resume_probe_failed_sid = Some(sid.into());
                let before = inst.conversation_state();
                let result = inst.prepare_launch_command(before.clone());
                assert!(result.is_err(), "{tool} must not delegate an unattested ID");
                assert_eq!(inst.conversation_state(), before);
                assert_eq!(inst.resume_probe_failed_sid.as_deref(), Some(sid));
                assert_eq!(
                    inst.omp_capture_generation.as_deref(),
                    Some("original-generation")
                );
            }
            if tool == "omp" {
                let mut inst = tool_instance(tool, project.to_str().unwrap());
                let native = inst.resolve_native_execution(None).unwrap();
                let store = &native.binding.stores[0];
                assert!(store.starts_with(root.path().canonicalize().unwrap()));
                let transcript = store.join(format!("original/time_{sid}.jsonl"));
                std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
                let foreign = root.path().join("foreign");
                std::fs::create_dir_all(&foreign).unwrap();
                for cwd in [&project, &foreign] {
                    std::fs::write(
                        &transcript,
                        format!(
                            "{}\n",
                            serde_json::json!({"type":"session","id":sid,"cwd":cwd})
                        ),
                    )
                    .unwrap();
                    let binding = inst
                        .asserted_resume_binding(sid, Some(&transcript))
                        .unwrap();
                    inst.set_agent_conversation(Some(sid.into()), Some(binding), None);
                    let before = inst.conversation_state();
                    let prepared = inst.prepare_launch_command(before.clone());
                    if cwd == &project {
                        let prepared = prepared.unwrap();
                        assert!(
                            prepared.is_existing,
                            "a bound transcript must resume, not start fresh"
                        );
                        assert_eq!(
                            prepared.execution.unwrap().omp.unwrap().layout.sessions,
                            transcript.parent().unwrap().canonicalize().unwrap()
                        );
                    } else {
                        assert!(prepared.is_err(), "a foreign working directory must refuse");
                    }
                    assert_eq!(inst.conversation_state(), before);
                }
                std::fs::remove_file(&transcript).unwrap();
                let before = inst.conversation_state();
                assert!(inst.prepare_launch_command(before.clone()).is_err());
                assert_eq!(inst.conversation_state(), before);
            }
        }
    }

    /// A positional OMP argument is a turn. The pane that opened the conversation
    /// sends it once; a relaunch resumes instead of sending it again.
    #[test]
    #[serial_test::serial]
    fn omp_relaunch_keeps_its_flags_but_not_the_startup_prompt() {
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&root.path().join("app"));
        let _omp_env = crate::session::test_support::EnvGuard::unset(
            &crate::session::capture::OMP_STORE_ENV_KEYS,
        );
        let _env =
            crate::session::test_support::EnvGuard::set(&[("HOME", root.path().to_path_buf())]);
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let _omp = crate::session::test_support::install_login_shell_path_command(
            root.path(),
            "omp",
            "#!/bin/sh\nexit 0\n",
        );
        let sid = "11111111-2222-4333-8444-555555555555";
        let extra_args = "--model haiku 'Reply with exactly: ok'";

        let mut fresh = tool_instance("omp", project.to_str().unwrap());
        fresh.extra_args = extra_args.into();
        let command = fresh
            .prepare_launch_command(fresh.conversation_state())
            .unwrap()
            .command
            .expect("fresh launch command");
        assert!(command.contains("Reply with exactly"), "{command}");

        let mut resumed = tool_instance("omp", project.to_str().unwrap());
        resumed.extra_args = extra_args.into();
        let native = resumed.resolve_native_execution(None).unwrap();
        let transcript = native.binding.stores[0].join(format!("original/time_{sid}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            format!(
                "{}\n",
                serde_json::json!({"type":"session","id":sid,"cwd":project})
            ),
        )
        .unwrap();
        let binding = resumed
            .asserted_resume_binding(sid, Some(&transcript))
            .unwrap();
        // A custom command that ends on a value-taking option keeps the value
        // that this session supplies in its extra args.
        let mut custom = resumed.clone();
        custom.command = "omp --model".into();
        custom.extra_args = "haiku 'Reply with exactly: ok'".into();
        custom.set_agent_conversation(
            Some(sid.into()),
            Some(
                resumed
                    .asserted_resume_binding(sid, Some(&transcript))
                    .unwrap(),
            ),
            None,
        );
        assert_eq!(custom.launch_extra_args(None), "haiku");
        // A command whose last word is a consumed value leaves no pending option,
        // so the message here is still a message.
        let mut consumed = custom.clone();
        consumed.command = "omp --system-prompt --model".into();
        consumed.extra_args = "'Reply with exactly: ok'".into();
        assert_eq!(consumed.launch_extra_args(None), "");
        // A trailing optional value does not swallow the next option's own value.
        let mut planned = custom.clone();
        planned.command = "omp --plan".into();
        planned.extra_args = "--model haiku 'Reply with exactly: ok'".into();
        assert_eq!(planned.launch_extra_args(None), "--model haiku");
        let mut replaced = custom.clone();
        replaced.extra_args_delivered_turns = Some(Vec::new());
        assert_eq!(
            replaced.launch_extra_args(None),
            "haiku 'Reply with exactly: ok'"
        );
        // An explicit target has not received this prompt yet, so its turn is new.
        for intent in [
            ResumeIntent::Fork { from: sid.into() },
            ResumeIntent::Use(sid.into()),
        ] {
            let mut explicit = custom.clone();
            explicit.resume_intent = intent.clone();
            assert_eq!(
                explicit.launch_extra_args(None),
                "haiku 'Reply with exactly: ok'",
                "{intent:?}"
            );
            // Once the one-shot fork is consumed, the restart strips it.
            explicit.resume_intent = ResumeIntent::Default;
            assert_eq!(explicit.launch_extra_args(None), "haiku");
        }

        resumed.set_agent_conversation(Some(sid.into()), Some(binding), None);
        let prepared = resumed
            .prepare_launch_command(resumed.conversation_state())
            .unwrap();
        assert!(prepared.is_existing);
        let command = prepared.command.expect("resume command");
        assert!(command.contains(&format!("--resume {sid}")), "{command}");
        assert!(command.contains("--model haiku"), "{command}");
        assert!(!command.contains("Reply with exactly"), "{command}");

        // A stored command can carry the turn itself, not only the appended arguments: the
        // first launch sends it and a relaunch that replays the conversation does not.
        let mut stored = resumed.clone();
        stored.command = "omp --model haiku 'Reply with exactly: ok'".into();
        stored.extra_args = String::new();
        let command = stored
            .prepare_launch_command(stored.conversation_state())
            .unwrap()
            .command
            .expect("resume command");
        assert!(command.contains(&format!("--resume {sid}")), "{command}");
        assert!(command.contains("--model haiku"), "{command}");
        assert!(!command.contains("Reply with exactly"), "{command}");

        let mut supplied = stored.clone();
        supplied.command = "omp --model haiku 'Reply with exactly: ok' 'and then stop'".into();
        supplied.command_delivered_turns = Some(vec!["Reply with exactly: ok".into()]);
        let command = supplied
            .prepare_launch_command(supplied.conversation_state())
            .unwrap()
            .command
            .expect("resume command");
        assert!(command.contains(&format!("--resume {sid}")), "{command}");
        assert!(command.contains("--model haiku"), "{command}");
        assert!(command.contains("and then stop"), "{command}");
        assert!(!command.contains("Reply with exactly"), "{command}");

        let mut appended = resumed.clone();
        appended.extra_args = "--model haiku 'Reply with exactly: ok' 'and then stop'".into();
        appended.extra_args_delivered_turns = Some(vec!["Reply with exactly: ok".into()]);
        let command = appended
            .prepare_launch_command(appended.conversation_state())
            .unwrap()
            .command
            .expect("resume command");
        assert!(command.contains(&format!("--resume {sid}")), "{command}");
        assert!(command.contains("--model haiku"), "{command}");
        assert!(command.contains("and then stop"), "{command}");
        assert!(!command.contains("Reply with exactly"), "{command}");

        let mut first = tool_instance("omp", project.to_str().unwrap());
        first.command = "omp --model haiku 'Reply with exactly: ok'".into();
        let command = first
            .prepare_launch_command(first.conversation_state())
            .unwrap()
            .command
            .expect("fresh launch command");
        assert!(command.contains("Reply with exactly"), "{command}");
    }

    #[test]
    #[serial_test::serial]
    fn migration_unattributed_pins_resume_against_configured_store() {
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&root.path().join("app"));
        // $HOME is the last store fallback, so pin it to the fixture root.
        let _env = EnvGuard::set(&[("HOME", root.path().to_str().unwrap())]);
        let _unset = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let _claude = crate::session::test_support::install_login_shell_path_command(
            root.path(),
            "claude",
            "#!/bin/sh\nexit 1\n",
        );
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let store = root.path().join("account");
        std::fs::create_dir_all(&store).unwrap();
        let profile = "unattributed-store";
        let parent = "11111111-2222-4333-8444-555555555555";
        let child = "22222222-3333-4444-8555-666666666666";
        let config =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            config,
            format!(
                "[session.agent_config_dir]\nclaude = {:?}\n",
                store.to_str().unwrap()
            ),
        )
        .unwrap();

        // Pre-upgrade rows: a pinned conversation and a forked child, neither
        // of which recorded a binding.
        let mut pinned = tool_instance("claude", project.to_str().unwrap());
        pinned.agent_session_id = Some(parent.into());
        pinned.resume_intent = ResumeIntent::Use(parent.into());
        let mut forked = tool_instance("claude", project.to_str().unwrap());
        forked.agent_session_id = Some(child.into());
        forked.resume_intent = ResumeIntent::Fork {
            from: parent.into(),
        };
        crate::session::storage::Storage::new_unwatched(profile)
            .unwrap()
            .update(|rows, _| {
                *rows = vec![pinned, forked];
                Ok(())
            })
            .unwrap();

        // Pin below v031 so only the provenance migration and its successors touch this fixture.
        std::fs::write(
            crate::session::get_app_dir()
                .unwrap()
                .join(".schema_version"),
            "30",
        )
        .unwrap();
        crate::migrations::run_migrations().unwrap();

        let rows = crate::session::storage::Storage::new_unwatched(profile)
            .unwrap()
            .load()
            .unwrap();
        let pin = bound_row(&rows, profile, parent);
        let fork = bound_row(&rows, profile, child);
        assert_eq!(
            pin.resume_binding,
            Some(ConversationBinding::unknown(parent))
        );
        assert_eq!(
            pin.agent_session_binding,
            Some(ConversationBinding::unknown(parent))
        );
        assert_eq!(
            fork.resume_binding,
            Some(ConversationBinding::unknown(parent))
        );
        assert_eq!(
            fork.agent_session_binding,
            Some(ConversationBinding::unknown(child))
        );

        for (row, forks) in [(&pin, false), (&fork, true)] {
            let prepared = prepared_launch(row);
            let command = prepared.command.clone().unwrap();
            assert!(command.contains(&format!("--resume {parent}")), "{command}");
            // Nothing recorded a store, so the launch has to take the store
            // that current configuration names, resolved to its real path.
            assert_eq!(
                prepared.execution.unwrap().binding.stores[0],
                path_identity(&store),
                "{command}"
            );
            // A pin resumes its own conversation; a fork writes a new one.
            assert_eq!(command.contains("--fork-session"), forks, "{command}");
            assert_eq!(command.contains("--session-id"), forks, "{command}");
        }

        // An explicit pin still needs a binding that names its own
        // conversation, whatever its provenance.
        let mut foreign = pin.clone();
        foreign.resume_binding = Some(ConversationBinding::unknown(child));
        let error = foreign
            .prepare_launch_command(foreign.conversation_state())
            .err()
            .expect("a pin naming another conversation stays refused")
            .to_string();
        assert!(
            error.contains("conversation provenance is unknown"),
            "{error}"
        );

        // Provenance that contradicts an attached execution identity is not
        // the migration's shape, so it buys nothing.
        let mut contradictory = pin.clone();
        let mut asserted = contradictory.asserted_resume_binding(parent, None).unwrap();
        asserted.provenance = crate::session::ConversationProvenance::Unknown;
        contradictory.resume_binding = Some(asserted);
        let error = contradictory
            .prepare_launch_command(contradictory.conversation_state())
            .err()
            .expect("a contradictory provenance stays refused")
            .to_string();
        assert!(
            error.contains("has not been observed or explicitly asserted"),
            "{error}"
        );
    }

    /// The migrated row that names `sid`; load does not stamp the launch's config profile.
    fn bound_row(rows: &[Instance], profile: &str, sid: &str) -> Instance {
        let mut row = rows
            .iter()
            .find(|row| row.agent_session_id.as_deref() == Some(sid))
            .unwrap_or_else(|| panic!("migration left no row bound to {sid}"))
            .clone();
        row.source_profile = profile.into();
        row
    }

    fn declared_env_agent<'a>(
        launch_env: &'a [(&'a str, &'a str)],
        container_env: &'a [(&'a str, &'a str)],
    ) -> crate::agents::AgentDef<'a> {
        crate::agents::AgentDef {
            launch_env,
            container_env,
            ..crate::agents::agent("test", "test", "test")
        }
    }

    #[test]
    #[serial_test::serial]
    fn host_launch_applies_declared_env_as_quoted_assignments() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let inst = Instance::new("declared-env", temp.path().to_str().unwrap());
        let agent = declared_env_agent(
            &[
                ("A_NOTE", "it's {instance_id} in {cwd}"),
                ("B_ROUTED", "x"),
                ("C_ID", "{launch_id}"),
            ],
            &[],
        );
        let routing = [("B_ROUTED".to_owned(), None)];
        let prefix = inst
            .host_declared_launch_env_prefix(Some(&agent), None, "launch-1", &routing)
            .unwrap();
        let cwd = crate::session::capture::canonicalize_or_raw(temp.path());
        let note = shell_escape(&format!("it's {} in {}", inst.id, cwd.display()));
        assert!(
            !prefix.contains(crate::hooks::SESSION_SOURCE_ENV),
            "{prefix}"
        );
        assert_eq!(prefix, format!("A_NOTE={note} C_ID='launch-1' "));
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_exec_env_carries_declared_env_and_leaves_shared_keys_to_container_env() {
        use super::super::test_helpers::test_sandbox;

        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let mut inst = Instance::new("declared-env", temp.path().to_str().unwrap());
        inst.sandbox_info = Some(test_sandbox("declared-env", Some("/workspace/p")));
        let agent = declared_env_agent(
            &[("WORK", "{cwd}|{home}|{launch_id}"), ("SHARED", "launch")],
            &[("SHARED", "container")],
        );
        let config = crate::session::config::Config::default();
        let env = inst
            .sandbox_launch_environment(Some(&agent), None, "default", Some("L1"), &config, &[])
            .unwrap()
            .env;
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("WORK"), Some("/workspace/p|/root|L1"));
        assert_eq!(get("SHARED"), None);

        let templates = [("DIR", "{instance_dir}")];
        let agent = declared_env_agent(&templates, &[]);
        let mounted_dir = format!(
            "{}/{}",
            crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER,
            inst.id
        );
        let bind = |container_path: &str, read_only| crate::containers::VolumeMount {
            host_path: "/host/hooks".into(),
            container_path: container_path.into(),
            read_only,
        };
        let launch = |mounts: &[crate::containers::VolumeMount]| {
            inst.sandbox_launch_environment(
                Some(&agent),
                None,
                "default",
                Some("L1"),
                &config,
                mounts,
            )
        };
        assert!(launch(&[]).is_err(), "no mount behind {{instance_dir}}");
        assert!(launch(&[bind(&mounted_dir, true)]).is_err());
        let env = launch(&[bind(&mounted_dir, false)]).unwrap().env;
        assert!(env.contains(&("DIR".to_owned(), mounted_dir)), "{env:?}");
    }

    #[tokio::test]
    #[serial_test::serial(hook_base)]
    async fn prime_host_terminal_takeover_dispatches_once_and_keeps_native_fallback() {
        use crate::session::test_support::{
            install_agent_plugin, install_login_shell_path_command, isolate_app_dir_at,
        };
        const ID: &str = "agent-of-empires.prime-agent";
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = isolate_app_dir_at(temp.path());
        let starts = temp.path().join("daemon-starts");
        let script = format!(
            r#"#!/bin/sh
case "$1" in
    --mode) echo started >> '{}' ;;
    shutdown) printf '%s\n' '{{"failed":[]}}'; exit 0 ;;
esac
exit 41
"#,
            starts.display()
        );
        let _native = install_login_shell_path_command(temp.path(), "prime-agent", &script);
        crate::plugin::reload_registry();

        let make_row = |args: &str| {
            let mut row = Instance::new("prime-fixture", temp.path().to_str().unwrap());
            row.tool = "prime-agent".into();
            row.extra_args = args.into();
            row
        };
        let prepare_with = |args: &str| {
            let mut row = make_row(args);
            row.prepare_launch_command(row.conversation_state())
        };
        let prepare = || prepare_with("");
        let absent = prepare().unwrap();
        assert!(absent.launch_declaration.is_none());
        assert_eq!(
            absent.execution.unwrap().program.file_name().unwrap(),
            "prime-agent"
        );

        let manifest = r#"
id = "agent-of-empires.prime-agent"
name = "Prime fixture"
version = "1.0.0"
api_version = 21
[[agent_integrations]]
tool = "prime-agent"
command = "prime-agent"
[agent_integrations.launch]
"#;
        install_agent_plugin(ID, manifest);
        crate::session::update_config(|config| {
            let grant = config.plugins.get_mut(ID).unwrap().grant.as_mut().unwrap();
            grant.takeover_policy = Some(aoe_plugin_api::PluginManifest::hash_bytes(b"[]"));
        })
        .unwrap();
        crate::plugin::reload_registry();
        let stale_consent = prepare().unwrap();
        assert!(stale_consent.launch_declaration.is_none());
        assert_eq!(
            stale_consent
                .execution
                .unwrap()
                .program
                .file_name()
                .unwrap(),
            "prime-agent"
        );

        install_agent_plugin(ID, manifest);
        for args in ["--no-session", "--mode rpc", "--mode daemon", "--mode acp"] {
            let unmanaged = prepare_with(args).unwrap();
            assert!(unmanaged.launch_declaration.is_none(), "{args}");
            assert!(unmanaged.execution.is_none(), "{args}");
            let command = unmanaged.command.unwrap();
            assert!(
                command.contains("prime-agent") && command.contains(args),
                "{command}"
            );
        }

        let store_args = "--session-dir .prime/agent/native-session-dir";
        let custom_store = prepare_with(store_args).unwrap().execution.unwrap().binding;
        assert_eq!(
            custom_store.stores,
            [temp
                .path()
                .canonicalize()
                .unwrap()
                .join(".prime/agent/native-session-dir")]
        );

        let mut previously_native = make_row("");
        previously_native.capture_started_at = Some(std::time::SystemTime::now());
        let native_restart = previously_native
            .prepare_launch_command(previously_native.conversation_state())
            .unwrap();
        assert!(native_restart.launch_declaration.is_none());

        let mut plugin_row = make_row("");
        let selected = plugin_row
            .prepare_launch_command(plugin_row.conversation_state())
            .unwrap();
        plugin_row.capture_started_at = Some(std::time::SystemTime::now());
        plugin_row.record_launch_declaration(selected.launch_declaration.clone());
        let owner = selected.launch_declaration.unwrap();
        assert_eq!(owner.plugin, ID);
        assert_eq!(owner.command, "prime-agent");
        let execution = selected.execution.unwrap();
        assert_eq!(execution.binding.agent, "prime-agent");
        let runtime = prime_runtime_for_capture(execution.capture.as_ref()).unwrap();
        let failure = crate::process::prime::run(crate::process::prime::PrimeRunnerArgs {
            runtime: serde_json::to_string(runtime).unwrap(),
            daemon_command: None,
            rewind_container_env: false,
            command: vec!["sh".into(), "-c".into(), "exit 42".into()],
        })
        .await
        .unwrap_err();
        assert!(format!("{failure:#}").contains("Prime daemon exited during startup"));
        assert_eq!(std::fs::read_to_string(starts).unwrap(), "started\n");
        assert!(!runtime.directory.exists());

        let restart = plugin_row
            .prepare_launch_command(plugin_row.conversation_state())
            .unwrap();
        assert_eq!(restart.launch_declaration.as_ref(), Some(&owner));

        let sid = "11111111-2222-4333-8444-555555555555";
        plugin_row.set_agent_conversation(
            Some(sid.into()),
            Some(ConversationBinding {
                session_id: sid.into(),
                execution: Some(execution.binding),
                provenance: ConversationProvenance::Observed,
                transcript_path: None,
            }),
            None,
        );
        plugin_row.preflight_resume_launch().unwrap();
        let continued = plugin_row
            .prepare_launch_command(plugin_row.conversation_state())
            .unwrap();
        assert_eq!(continued.launch_declaration.as_ref(), Some(&owner));
        assert!(continued
            .command
            .unwrap()
            .contains(&format!("--resume {sid}")));

        plugin_row.resume_intent = ResumeIntent::Use(sid.into());
        plugin_row.resume_binding = plugin_row.agent_session_binding.clone();
        let fallback = plugin_row
            .prepare_launch_command(plugin_row.conversation_state())
            .unwrap();
        assert!(fallback.launch_declaration.is_none());
        plugin_row.record_launch_declaration(fallback.launch_declaration);
        let mut plugin_row: Instance =
            serde_json::from_slice(&serde_json::to_vec(&plugin_row).unwrap()).unwrap();
        let still_pinned = plugin_row
            .prepare_launch_command(plugin_row.conversation_state())
            .unwrap();
        assert!(still_pinned.launch_declaration.is_none());
        plugin_row.resume_intent = ResumeIntent::Default;
        plugin_row.resume_binding = None;
        let next = plugin_row
            .prepare_launch_command(plugin_row.conversation_state())
            .unwrap();
        assert_eq!(next.launch_declaration.as_ref(), Some(&owner));

        let super::super::execution::NativeAgent::Declared(prepared_agent) =
            next.execution.unwrap().agent
        else {
            panic!("owned restart should prepare a declared launch");
        };
        crate::plugin::reload_registry();
        assert!(prepared_agent.dispatch_with_host_terminal_grant(std::convert::identity));
        let mut pending = make_row("");
        let mut prepared = pending
            .prepare_launch_command(pending.conversation_state())
            .unwrap();
        assert_eq!(prepared.launch_declaration.as_ref(), Some(&owner));
        crate::session::update_config(|config| config.plugins.get_mut(ID).unwrap().enabled = false)
            .unwrap();
        crate::plugin::reload_registry();
        if crate::tmux::is_tmux_available() {
            use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_command, TmuxTestSession};

            let storage = crate::session::Storage::new_unwatched("prime-revoked-dispatch").unwrap();
            pending.source_profile = storage.profile().to_owned();
            storage
                .update(|rows, _| {
                    rows.push(pending.clone());
                    Ok(())
                })
                .unwrap();
            let generation = pending
                .acquire_lifecycle_reservation(
                    &storage,
                    LifecycleOperation::Launch,
                    Some(Status::Starting),
                )
                .unwrap();
            let name = pending.tmux_session().unwrap().name().to_owned();
            let _pane = TmuxTestSession::from_name(&name);
            let dispatches = temp.path().join("revoked-dispatches");
            // Keep the spawned pane alive without requiring a real Prime daemon in this fixture.
            prepared.command = Some(format!(
                "echo spawned >> '{}'; exec sleep 60",
                dispatches.display()
            ));
            _ = pending
                .spawn_prepared_launch(None, &storage, prepared)
                .unwrap_or_else(|failure| panic!("{:#}", failure.error));
            wait_for_pane_command(&only_pane_id(&name), "sleep");
            pending
                .commit_lifecycle_launch(&storage, generation, false, None)
                .unwrap();
            let rows = storage.load().unwrap();
            let stored = rows.iter().find(|row| row.id == pending.id).unwrap();
            assert!(stored.launch_declaration.is_none());
            assert!(stored.host_terminal_takeover_owner.is_none());
            assert_eq!(std::fs::read_to_string(dispatches).unwrap(), "spawned\n");
        }
        let disabled = plugin_row
            .prepare_launch_command(plugin_row.conversation_state())
            .unwrap();
        assert!(disabled.launch_declaration.is_none());
        assert_eq!(
            disabled.execution.unwrap().program.file_name().unwrap(),
            "prime-agent"
        );

        crate::session::update_config(|config| {
            let plugin = config.plugins.get_mut(ID).unwrap();
            plugin.enabled = true;
            plugin.grant = None;
        })
        .unwrap();
        crate::plugin::reload_registry();
        assert!(plugin_row
            .prepare_launch_command(plugin_row.conversation_state())
            .unwrap()
            .launch_declaration
            .is_none());

        install_agent_plugin(ID, manifest);
        let reapproved = plugin_row
            .prepare_launch_command(plugin_row.conversation_state())
            .unwrap();
        assert_eq!(reapproved.launch_declaration.as_ref(), Some(&owner));

        let mut resume = Instance::new("prime-fixture", temp.path().to_str().unwrap());
        resume.tool = "prime-agent".into();
        resume.extra_args = store_args.into();
        resume.launch_declaration = Some(owner);
        resume.capture_started_at = plugin_row.capture_started_at;
        resume.resume_intent = ResumeIntent::Use(sid.into());
        resume.resume_binding = Some(ConversationBinding {
            session_id: sid.into(),
            execution: Some(custom_store.clone()),
            provenance: ConversationProvenance::Observed,
            transcript_path: None,
        });
        let resumed = resume
            .prepare_launch_command(resume.conversation_state())
            .unwrap();
        assert!(resumed.launch_declaration.is_none());
        assert_eq!(
            resumed.execution.unwrap().binding.stores,
            custom_store.stores
        );
        resume.resume_intent = ResumeIntent::Fork { from: sid.into() };
        assert!(resume.resolve_host_terminal_takeover().unwrap().is_none());

        let with_metadata = manifest.replace("api_version = 21", "api_version = 72");
        for ineligible in [
            manifest.replace("command = \"prime-agent\"", "command = \"prime-wrapper\""),
            manifest.replace(
                "command = \"prime-agent\"",
                "command = \"PRIME_AGENT_SESSION_DIR=other prime-agent\"",
            ),
            format!("{with_metadata}\n[agent_integrations.launch.env]\nEXTRA = \"value\""),
            format!("{with_metadata}\nready_markers = [\"input ready\"]"),
            format!("{with_metadata}\nyolo = {{kind = \"flag\", flag = \"--no-session\"}}"),
        ] {
            let parsed = aoe_plugin_api::PluginManifest::from_toml_str(&ineligible).unwrap();
            let disclosure = crate::plugin::agent_integration::host_terminal_consent_line(
                ID,
                &parsed.agent_integrations[0],
            )
            .unwrap();
            assert!(disclosure.contains("Does not replace bundled launch"));
            install_agent_plugin(ID, &ineligible);
            assert!(prepare().unwrap().launch_declaration.is_none());
        }
        let wrapper = manifest.replace("command = \"prime-agent\"", "command = \"prime-wrapper\"");
        install_agent_plugin(ID, &wrapper);
        crate::session::update_config(|config| {
            let grant = config.plugins.get_mut(ID).unwrap().grant.as_mut().unwrap();
            grant.takeover_policy = Some(aoe_plugin_api::PluginManifest::hash_bytes(
                br#"[["prime-agent","HostTerminal"]]"#,
            ));
        })
        .unwrap();
        let upgraded = crate::plugin::reload_registry();
        assert!(upgraded.active().any(|plugin| plugin.id() == ID));
        assert!(prepare().unwrap().launch_declaration.is_none());
        let status_claim = with_metadata
            .replace(
                "api_version = 72",
                "api_version = 72\ncapabilities = [\"session.integration\"]",
            )
            .replace(
                "tool = \"prime-agent\"",
                "tool = \"prime-agent\"\nprovider_versions = [\"=0.10.0\"]\nreplies = true",
            );
        install_agent_plugin(
            "acme.alias-status",
            r#"
id = "acme.alias-status"
name = "Alias status"
version = "1.0.0"
api_version = 39
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "alias-status"
command = "alias-status"
provider_versions = ["=1.0.0"]
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
status = "running"
contains = "working"
"#,
        );
        let mut native_row = make_row("");
        native_row.status = Status::Running;
        native_row.detect_as = "alias-status".into();
        let status = |row: &Instance| crate::plugin::agent_integration::owned_status(row, false);
        assert!(crate::plugin::agent_integration::owns_status(
            &native_row,
            "alias-status",
            native_row.status,
        ));
        assert_eq!(status(&native_row), None);
        install_agent_plugin(ID, &status_claim);
        assert_eq!(status(&native_row), Some((Status::Unknown, false)));
        native_row.launch_declaration = Some(LaunchDeclaration {
            plugin: ID.into(),
            command: "prime-agent".into(),
        });
        assert_eq!(status(&native_row), Some((Status::Unknown, false)));
        assert!(crate::plugin::agent_integration::replies_configured(
            &native_row
        ));
        install_agent_plugin(ID, manifest);
        assert_eq!(status(&native_row), None);
        assert!(!crate::plugin::agent_integration::replies_configured(
            &native_row
        ));
        let ordinary = prepare_with("--model test-model").unwrap();
        assert_eq!(ordinary.launch_declaration.unwrap().plugin, ID);
        assert!(ordinary.command.unwrap().contains("--model test-model"));
        for flag in ["--resume", "--fork"] {
            let error = prepare_with(&format!("{flag} prior-id"))
                .err()
                .expect("native conversation selector must be refused");
            assert!(format!("{error:#}").contains(&format!("argument {flag} is not supported")));
        }
    }

    fn prepared_launch(row: &Instance) -> PreparedLaunch {
        let mut row = row.clone();
        row.prepare_launch_command(row.conversation_state())
            .expect("a conversation migration left unattributed must resume")
    }

    /// A literal `NAME=value` prefix must not outrank the attested store: the
    /// frozen launch runs `env`, which would otherwise reassign the key the
    /// snapshot already exports.
    #[test]
    #[serial_test::serial]
    fn a_recorded_store_outranks_a_literal_prefix_assignment() {
        let _app = crate::session::test_support::isolate_app_dir();
        let stub = tempfile::tempdir().unwrap();
        let _claude = crate::session::test_support::install_login_shell_path_command(
            stub.path(),
            "claude",
            "#!/bin/sh\nexit 1\n",
        );
        let home = dirs::home_dir().unwrap();
        let app = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(&app).unwrap();
        let project = home.join("project-prefix-conflict");
        std::fs::create_dir_all(&project).unwrap();
        let profile = crate::session::config::effective_profile("");
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
        let sid = "99999999-8888-7777-6666-555555555555";
        for root in ["recorded", "prefix"] {
            std::fs::create_dir_all(home.join(root)).unwrap();
        }
        std::fs::write(
            app.join("config.toml"),
            "[session.agent_config_dir]\nclaude = \"~/recorded\"\n",
        )
        .unwrap();

        let mut inst = Instance::new("claude-prefix-conflict", project.to_str().unwrap());
        inst.tool = "claude".into();
        // The stored command carries a different store than the recorded binding.
        inst.command = format!(
            "CLAUDE_CONFIG_DIR={} claude",
            shell_words::quote(&home.join("prefix").to_string_lossy()),
        );
        inst.source_profile = profile.clone();
        inst.agent_session_id = Some(sid.into());
        inst.agent_session_binding = Some(crate::session::ConversationBinding {
            session_id: sid.into(),
            provenance: crate::session::ConversationProvenance::Asserted,
            transcript_path: None,
            execution: Some(
                inst.resolve_native_execution(None)
                    .expect("the recorded entry attests a store")
                    .binding,
            ),
        });
        inst.resume_intent = crate::session::ResumeIntent::Default;
        let transcript = home
            .join("recorded/projects")
            .join(crate::session::capture::encode_claude_project_path(
                &crate::session::capture::canonicalize_or_raw(project.to_str().unwrap())
                    .to_string_lossy(),
            ))
            .join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "conversation\n").unwrap();

        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .expect("a recorded store must still launch");
        let command = prepared.command.expect("the launch has a command");
        // The launch is a wrapped login shell, so the arguments live inside the
        // here-document; asserting on `parsed.assignments` would never fail.
        // This is the end-to-end wiring check: the conflicting prefix must not
        // reach the final command at all.
        let prefix_store = home.join("prefix");
        assert!(
            !command.contains(prefix_store.to_string_lossy().as_ref()),
            "the conflicting prefix store must not reach the launch: {command}"
        );
        let execution = prepared.execution.expect("managed launch execution");
        let routed = execution
            .host_command()
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new("CLAUDE_CONFIG_DIR"))
            .map(|(_, value)| {
                value
                    .map(std::ffi::OsStr::to_string_lossy)
                    .map(|v| v.into_owned())
            });
        assert_eq!(
            routed,
            Some(Some(
                home.join("recorded")
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )),
            "the effective launch environment must match the attested binding"
        );

        // The same conflict with no recorded conversation: the configured store
        // is then the only authority the prefix must yield to.
        let mut configured = Instance::new("claude-configured-conflict", project.to_str().unwrap());
        configured.tool = "claude".into();
        configured.command = inst.command.clone();
        configured.source_profile = profile.clone();
        let prepared = configured
            .prepare_launch_command(configured.conversation_state())
            .expect("a configured store must still launch");
        let command = prepared.command.expect("the launch has a command");
        assert!(
            !command.contains(prefix_store.to_string_lossy().as_ref()),
            "a configured store must outrank the prefix too: {command}"
        );
        let execution = prepared.execution.expect("configured launch execution");
        let routed = execution
            .host_command()
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new("CLAUDE_CONFIG_DIR"))
            .map(|(_, value)| {
                value
                    .map(std::ffi::OsStr::to_string_lossy)
                    .map(|v| v.into_owned())
            });
        assert_eq!(
            routed,
            Some(Some(
                home.join("recorded")
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )),
            "the configured store must be the launched store"
        );
    }

    /// A typed title rides the first launch as the agent's own session name, quoted, and only
    /// once the setting is on: with it off the agent is not even probed for the flag.
    #[test]
    #[serial_test::serial]
    fn a_typed_title_names_the_agent_only_when_the_setting_is_on() {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp_home.path());
        let project = temp_home.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let probed = temp_home.path().join("probed");
        let _claude = install_claude_help_stub(temp_home.path(), CLAUDE_HELP_WITH_NAME, &probed);

        let mut claude = tool_instance("claude", project.to_str().unwrap());
        claude.title = "O'Brien's plan".to_string();
        claude.first_launch_names_agent = true;
        let command = attested_host_command(&mut claude);
        assert!(!command.contains("--name"), "off by default: {command}");
        assert!(
            !probed.exists(),
            "the agent was probed with the setting off"
        );

        set_name_agent_session(&claude, true);
        let command = attested_host_command(&mut claude);
        let expected = format!("--name {}", shell_escape("O'Brien's plan"));
        assert!(
            command.contains(&expected),
            "want: {expected}\ngot:  {command}"
        );
        assert!(probed.exists(), "the setting on probes the agent");
    }

    /// A shared Codex daemon runs hooks under its spawner's env, so every session's status would
    /// land on one pane's id. The flag must follow the Codex the session launches, not AoE's own.
    #[test]
    #[serial_test::serial]
    fn codex_runs_its_own_app_server_only_where_the_selected_install_has_the_flag() {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp_home.path());
        let _namespace = owned_codex_namespace(temp_home.path());
        let project = temp_home.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let stub = |help: &str| {
            format!(
                "#!/bin/sh\ncase \"$1\" in --help) printf '%s\\n' {};; esac\nexit 0\n",
                shell_escape(help),
            )
        };
        let install_at = |dir: &std::path::Path, help: &str| {
            std::fs::create_dir_all(dir).unwrap();
            let path = dir.join("codex");
            std::fs::write(&path, stub(help)).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let with_flag = "      --no-daemon  Run without the shared background server";
        let without_flag = "      --model <MODEL>";
        let ambient = temp_home.path().join("ambient");
        let profile = temp_home.path().join("profile");
        let _path = crate::session::test_support::EnvGuard::set(&[(
            "PATH",
            format!("{}:/usr/bin:/bin", ambient.display()),
        )]);
        let mut codex = tool_instance("codex", project.to_str().unwrap());
        let select_profile_path = |codex: &Instance| {
            let mut config = crate::session::config::profile_config::ProfileConfig::default();
            config.overrides.insert(
                "environment".to_string(),
                serde_json::json!([format!("PATH={}:/usr/bin:/bin", profile.display())]),
            );
            crate::session::config::profile_config::save_profile_config(
                &codex.effective_profile(),
                &config,
            )
            .unwrap();
        };

        install_at(&ambient, with_flag);
        crate::agents::forget_agent_help_for_test();
        if crate::process::HAS_CODEX_MANAGED_PREFERENCES {
            let error = codex
                .resolve_native_execution(None)
                .err()
                .expect("unattested managed preferences must refuse");
            assert!(
                error
                    .to_string()
                    .contains("Codex managed preferences cannot be attested"),
                "{error:#}"
            );
            return;
        }
        let command = attested_host_command(&mut codex);
        assert_eq!(command.matches("--no-daemon").count(), 1, "{command}");

        codex.extra_args = "--no-daemon".into();
        let command = attested_host_command(&mut codex);
        assert_eq!(command.matches("--no-daemon").count(), 1, "{command}");
        codex.extra_args = String::new();

        install_at(&profile, without_flag);
        select_profile_path(&codex);
        crate::agents::forget_agent_help_for_test();
        let command = attested_host_command(&mut codex);
        assert!(
            !command.contains("--no-daemon"),
            "the profile selects an older install: {command}"
        );

        install_at(&ambient, without_flag);
        install_at(&profile, with_flag);
        crate::agents::forget_agent_help_for_test();
        let command = attested_host_command(&mut codex);
        assert_eq!(
            command.matches("--no-daemon").count(),
            1,
            "the profile selects a newer install: {command}"
        );
    }

    /// Sandboxes share the host fallback only through their private store.
    #[test]
    #[serial_test::serial]
    fn default_sandboxed_codex_resume_requires_a_verified_private_store() {
        use super::super::test_helpers::{
            admit_sandbox_fixture, install_container_transport, test_sandbox,
        };

        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut inst = tool_instance("codex", project.to_str().unwrap());
        inst.sandbox_info = Some(test_sandbox("codex-5477", Some("/workspace/project")));
        admit_sandbox_fixture(&inst);
        let config = inst.build_container_config_for_test().unwrap();
        let _transport = install_container_transport(temp.path(), "codex-5477", &config.volumes);
        std::fs::copy(
            temp.path().join("native-bin/prime-agent"),
            temp.path().join("native-bin/codex"),
        )
        .unwrap();
        let store = inst.sandbox_capture_store_dir().unwrap();
        std::fs::write(
            store.join("auth.json"),
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"t"}}"#,
        )
        .unwrap();
        let day = store.join("sessions/2026/11/08");
        std::fs::create_dir_all(&day).unwrap();
        let rollout = |sid: &str, cwd: &str| {
            std::fs::write(
                day.join(format!("rollout-2026-11-08T12-00-00-{sid}.jsonl")),
                format!(
                    "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid}\",\"cwd\":\"{cwd}\"}}}}\n"
                ),
            )
            .unwrap();
        };
        let local = "01a1bbfe-4006-73e2-849e-139baf24402c";
        let foreign = "01a1bbfe-4006-73e2-849e-139baf24402d";
        let unknown = "01a1bbfe-4006-73e2-849e-139baf24402e";
        rollout(local, "/workspace/project");
        rollout(foreign, "/workspace/other");
        let with_sid = |sid: &str| {
            let mut inst = inst.clone();
            inst.agent_session_id = Some(sid.into());
            inst
        };

        let mut admitted = with_sid(local);
        assert!(admitted.resolve_launch_execution().unwrap().is_none());
        admitted.preflight_resume_launch().unwrap();
        let prepared = admitted
            .prepare_launch_command(admitted.conversation_state())
            .unwrap();
        assert!(prepared.is_existing);
        let command = prepared.command.unwrap();
        assert!(command.contains(&format!("resume {local}")), "{command}");
        // No execution, so the launch marks its processes with an id of its own and records it.
        let recorded = prepared
            .sandbox_launch
            .expect("an execution-less launch is recorded");
        assert_eq!(recorded.container.id, "fixture:codex-5477");
        assert_eq!(
            uuid::Uuid::parse_str(&recorded.launch_id)
                .unwrap()
                .hyphenated()
                .to_string(),
            recorded.launch_id
        );
        assert!(
            prepared.launch_env.container.contains(&(
                crate::hooks::SESSION_SOURCE_ENV.to_owned(),
                recorded.launch_id.clone()
            )),
            "{:?}",
            prepared.launch_env.container
        );

        let binding = |session_id: &str, agent: &str, stores: Vec<PathBuf>| {
            let mut binding = ConversationBinding::unknown(session_id);
            binding.execution = Some(crate::session::ExecutionBinding {
                agent: agent.into(),
                stores,
                configuration: Vec::new(),
                exported_default_store: None,
                cwd: "/workspace/project".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
            });
            binding
        };
        let private = store.canonicalize().unwrap();
        let mut bound = with_sid(local);
        bound.agent_session_binding = Some(binding(local, "codex", vec![private.clone()]));
        assert!(bound.resolve_launch_execution().unwrap().is_none());

        let refused = |inst: Instance| {
            let error = inst.resolve_launch_execution().err().unwrap();
            assert_eq!(
                error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                ManagedResumeCause::CodexConversationUnverified,
                "{error:#}"
            );
        };
        refused(with_sid(foreign));
        refused(with_sid(unknown));
        let mut elsewhere = with_sid(local);
        elsewhere.agent_session_binding =
            Some(binding(local, "codex", vec![temp.path().join("shared")]));
        refused(elsewhere);
        let mut other_agent = with_sid(local);
        other_agent.agent_session_binding = Some(binding(local, "claude", vec![private]));
        refused(other_agent);
        let mut legacy = with_sid(local);
        legacy.sandbox_store_generation = 1;
        assert!(legacy.sandbox_capture_store_dir().is_none());
        refused(legacy);
        // A resolved home outside the private store refuses, though the rollout is there.
        let routed_home = project.join(".codex");
        std::fs::create_dir_all(&routed_home).unwrap();
        std::fs::copy(store.join("auth.json"), routed_home.join("auth.json")).unwrap();
        let mut routed = with_sid(local);
        routed.sandbox_info.as_mut().unwrap().extra_env =
            Some(vec!["CODEX_HOME=/workspace/project/.codex".into()]);
        refused(routed);
        // An explicit target stays on the attested path.
        let mut explicit = inst.clone();
        explicit.resume_intent = ResumeIntent::Use(local.into());
        assert!(explicit.resolve_launch_execution().is_err());

        let limited = crate::session::capture::with_codex_admission_scan_limit(2, || {
            with_sid(local).resolve_launch_execution().err().unwrap()
        });
        let chain = format!("{limited:#}");
        assert_eq!(
            limited.downcast_ref::<ManagedResumeRefused>().unwrap().0,
            ManagedResumeCause::CodexConversationUnverified,
            "{chain}"
        );
        assert!(chain.contains("more than 2 entries"), "{chain}");
        assert!(!chain.contains("ChatGPT"), "{chain}");

        // A declared store is still a private child; a wrapper may not resume at all.
        let declared_dir = temp.path().join("declared");
        let profile = "codex-5477-declared";
        let path =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(
                "[session.agent_execution_as]\nmy-codex-wrapper = \"codex\"\n\
                 [session.agent_config_dir]\ncodex = {dir:?}\nmy-codex-wrapper = {dir:?}\n",
                dir = declared_dir.to_str().unwrap(),
            ),
        )
        .unwrap();
        let mut declared = with_sid(local);
        declared.source_profile = profile.into();
        admit_sandbox_fixture(&declared);
        let config = declared.build_container_config_for_test().unwrap();
        let _declared_transport =
            install_container_transport(temp.path(), "codex-5477", &config.volumes);
        let declared_store = declared.sandbox_capture_store_dir().unwrap();
        assert!(declared_store.starts_with(&declared_dir));
        let declared_day = declared_store.join("sessions/2026/11/08");
        std::fs::create_dir_all(&declared_day).unwrap();
        std::fs::copy(store.join("auth.json"), declared_store.join("auth.json")).unwrap();
        let name = format!("rollout-2026-11-08T12-00-00-{local}.jsonl");
        std::fs::copy(day.join(&name), declared_day.join(&name)).unwrap();
        assert!(declared.resolve_launch_execution().unwrap().is_none());

        std::fs::copy(
            temp.path().join("native-bin/prime-agent"),
            temp.path().join("native-bin/my-codex-wrapper"),
        )
        .unwrap();
        let mut wrapped = declared.clone();
        wrapped.tool = "my-codex-wrapper".into();
        wrapped.command = "my-codex-wrapper".into();
        refused(wrapped.clone());
        let conversation = wrapped.conversation_state();
        assert!(wrapped.prepare_launch_command(conversation).is_err());
        assert_eq!(wrapped.agent_session_id.as_deref(), Some(local));
    }

    /// A ChatGPT login and a macOS host both hit the unreadable-policy refusal.
    #[test]
    #[serial_test::serial]
    fn default_codex_resume_without_attested_policy_requires_a_verified_rollout() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let store = temp.path().join(".codex");
        let day = store.join("sessions/2026/11/06");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            store.join("auth.json"),
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"t"}}"#,
        )
        .unwrap();
        let _env = EnvGuard::set(&[("CODEX_HOME", &store), ("CODEX_SQLITE_HOME", &store)]);
        // The login shell's startup files compete for the executable and the store.
        let ran = temp.path().join("ran");
        let install = |dir: &str, help: &str| {
            let dir = temp.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("codex");
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\ncase \"$1\" in --help) printf '%s\\n' {};; *) printf '%s\\n' \"$0\" \"$PWD\" \"$CODEX_HOME\" \"$CODEX_SQLITE_HOME\" \"${{CODEX_EXEC_SERVER_URL-unset}}\" \"$*\" > {};; esac\nexit 0\n",
                    shell_escape(help),
                    shell_escape(ran.to_str().unwrap()),
                ),
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            dir
        };
        let probed = install("probed", "      --no-daemon  Run without the daemon");
        let login = install("login", "      --model <MODEL>");
        let elsewhere = temp.path().join("elsewhere");
        std::fs::write(
            temp.path().join(".profile"),
            format!(
                "export PATH={}:$PATH CODEX_HOME={elsewhere} CODEX_SQLITE_HOME={elsewhere} CODEX_EXEC_SERVER_URL=ws://elsewhere\n",
                shell_escape(login.to_str().unwrap()),
                elsewhere = shell_escape(elsewhere.to_str().unwrap()),
            ),
        )
        .unwrap();
        let path = format!("{}:/usr/bin:/bin", probed.display());
        let _path = EnvGuard::set(&[("PATH", path.as_str()), ("SHELL", "/bin/sh")]);
        crate::agents::forget_agent_help_for_test();
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let local = "11111111-2222-4333-8444-555555555551";
        std::fs::write(
            day.join(format!("rollout-2026-11-06T12-00-00-{local}.jsonl")),
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{local}\",\"cwd\":{:?}}}}}\n",
                project.to_str().unwrap()
            ),
        )
        .unwrap();
        let instance = |sid: &str| {
            let mut inst = tool_instance("codex", project.to_str().unwrap());
            inst.agent_session_id = Some(sid.into());
            inst
        };

        let mut admitted = instance(local);
        assert!(admitted.resolve_launch_execution().unwrap().is_none());
        admitted.preflight_resume_launch().unwrap();
        let prepared = admitted
            .prepare_launch_command(admitted.conversation_state())
            .unwrap();
        assert!(prepared.is_existing);
        let command = prepared.command.unwrap();
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .env("HOME", temp.path())
            .env("PATH", &path)
            .stdin(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "{command}");
        let ran = std::fs::read_to_string(&ran).unwrap();
        let [program, cwd, home, sqlite, exec_server, args] =
            <[&str; 6]>::try_from(ran.lines().collect::<Vec<_>>()).unwrap();
        let canonical_store = store.canonicalize().unwrap();
        assert_eq!(Path::new(program), probed.join("codex"), "{command}");
        assert_eq!(
            Path::new(cwd).canonicalize().unwrap(),
            project.canonicalize().unwrap()
        );
        assert_eq!(
            [Path::new(home), Path::new(sqlite)],
            [canonical_store.as_path(); 2]
        );
        assert_eq!(exec_server, "unset");
        let words = shell_words::split(args).unwrap();
        assert!(
            words.windows(2).any(|pair| pair == ["resume", local]),
            "{words:?}"
        );
        assert_eq!(
            words.iter().filter(|word| *word == "--no-daemon").count(),
            1,
            "{words:?}"
        );

        let other_store = temp.path().join("other-store");
        std::fs::create_dir_all(&other_store).unwrap();
        // The bound execution decides before the rollout does.
        let bound = |agent: &str, store: &Path, filesystem: &str| {
            let mut bound = ConversationBinding::unknown(local);
            bound.provenance = ConversationProvenance::Observed;
            bound.execution = Some(ExecutionBinding {
                agent: agent.into(),
                stores: vec![store.to_path_buf()],
                configuration: Vec::new(),
                cwd: project.clone(),
                cwd_filesystem: "host".into(),
                filesystem: filesystem.into(),
                exported_default_store: None,
            });
            let mut inst = instance(local);
            inst.agent_session_binding = Some(bound);
            inst
        };
        let mut other_conversation = bound("codex", &canonical_store, "host");
        if let Some(binding) = other_conversation.agent_session_binding.as_mut() {
            binding.session_id = "11111111-2222-4333-8444-555555555552".into();
        }
        for inst in [
            bound("codex", &other_store, "host"),
            bound("codex", &canonical_store, "container"),
            bound("claude", &canonical_store, "host"),
            other_conversation,
        ] {
            let error = inst.resolve_launch_execution().err().unwrap();
            let chain = format!("{error:#}");
            assert_eq!(
                error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                ManagedResumeCause::CodexConversationUnverified,
                "{chain}"
            );
            assert!(chain.contains("/resume"), "{chain}");
            assert!(!chain.contains("rebind"), "{chain}");
        }
        let advice = ManagedResumeCause::CodexConversationUnverified.message();
        assert!(advice.contains("set-session-id <session> \"\""), "{advice}");
        assert!(
            advice.contains("aoe session show <session> --json"),
            "{advice}"
        );
        assert!(
            !advice.contains("set-session-id <session> <native-id>"),
            "{advice}"
        );

        // An explicit target stays on the attested path.
        let mut explicit = tool_instance("codex", project.to_str().unwrap());
        explicit.resume_intent = ResumeIntent::Use(local.into());
        assert!(explicit.resolve_launch_execution().is_err());

        let refused_cause = |inst: Instance| {
            inst.resolve_launch_execution()
                .err()
                .unwrap()
                .downcast_ref::<ManagedResumeRefused>()
                .unwrap()
                .0
        };
        // Credential surfaces leave the local rollout decisive on every platform;
        // routing AoE cannot read does not.
        let config = store.join("config.toml");
        let auth = store.join("auth.json");
        let chatgpt = std::fs::read(&auth).unwrap();
        std::fs::write(&config, "cli_auth_credentials_store = \"keyring\"\n").unwrap();
        assert!(instance(local)
            .resolve_launch_execution()
            .unwrap()
            .is_none());
        std::fs::remove_file(&config).unwrap();
        std::fs::remove_file(&auth).unwrap();
        assert!(instance(local)
            .resolve_launch_execution()
            .unwrap()
            .is_none());
        std::fs::write(&auth, chatgpt).unwrap();
        let project_config = project.join(".codex/config.toml");
        std::fs::create_dir_all(project_config.parent().unwrap()).unwrap();
        let keyring = "cli_auth_credentials_store = \"keyring\"\n";
        let remote = "[experimental_thread_store]\ntype = \"remote\"\n";
        for (user, in_project) in [
            ("profile = \"work\"\n".to_string(), ""),
            (remote.to_string(), ""),
            (format!("{keyring}{remote}"), ""),
            (keyring.to_string(), "profile = \"work\"\n"),
            (keyring.to_string(), remote),
        ] {
            std::fs::write(&config, &user).unwrap();
            std::fs::write(&project_config, in_project).unwrap();
            assert_eq!(
                refused_cause(instance(local)),
                ManagedResumeCause::CodexConversationUnverified,
                "{user}{in_project}"
            );
            let error = instance(local)
                .resolve_native_execution(None)
                .err()
                .unwrap();
            assert!(
                !format!("{error:#}").contains("keyring"),
                "routing must be what refuses: {error:#}"
            );
        }
        std::fs::remove_file(&config).unwrap();
        std::fs::remove_file(&project_config).unwrap();

        // A wrapper's lookup is its own, whatever the rollout says.
        let mut wrapper = instance(local);
        wrapper.command = "my-codex-wrapper".into();
        assert_ne!(
            refused_cause(wrapper),
            ManagedResumeCause::CodexConversationUnverified
        );

        if crate::process::HAS_CODEX_MANAGED_PREFERENCES {
            let preferences = &super::super::execution::CODEX_MANAGED_PREFERENCES_PRESENT;
            preferences.with(|present| present.set(true));
            let cause = refused_cause(instance(local));
            preferences.with(|present| present.set(false));
            assert_eq!(cause, ManagedResumeCause::CodexConversationUnverified);
        }

        // An unpinned launch would not read a declared store.
        let path = crate::session::config::profile_config::get_profile_config_path(
            &admitted.effective_profile(),
        )
        .unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!("[session.agent_config_dir]\ncodex = {store:?}\n"),
        )
        .unwrap();
        assert_eq!(
            refused_cause(instance(local)),
            ManagedResumeCause::CodexConversationUnverified
        );
    }
}
