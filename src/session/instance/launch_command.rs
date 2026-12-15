//! Building the shell command a session launches with.

use super::execution::{UnattestedCodexPolicy, UnpinnedCodexLaunch};
use super::*;
use crate::session::capture::CodexRolloutScanLimit;

#[cfg(test)]
thread_local! {
    static INVALIDATE_AFTER_HOST_BINARY_SELECT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) struct LaunchCommandParts {
    command: Option<String>,
    is_existing: bool,
    omp_capture_plan: Option<OmpCapturePlan>,
    launch_env: LaunchEnvironment,
    fork_mints_child: bool,
    fork_child_capturable: bool,
    sandbox_launch: Option<super::SandboxLaunch>,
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
    /// Relocated and store-adopted conversations require durable confirmation.
    pub(super) require_conversation_publication: bool,
}

type LaunchRouting = (
    Option<super::execution::NativeExecution>,
    Option<UnpinnedCodexLaunch>,
);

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
        agent.candidate_binaries().any(|bin| {
            execution
                .inputs
                .runs_host_path_binary(bin, &execution.program)
        })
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
    if !invocation
        .words
        .first()
        .is_some_and(|word| agent.matches_binary(word))
    {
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

/// Build the launch flags for a one-shot terminal fork. Returns the empty string for an unforkable
/// agent, an invalid id, or an agent whose store mints the child over its own API (mirroring
/// `build_resume_flags`'s fail-closed contract).
pub(super) fn build_fork_flags(
    tool: &str,
    parent_id: &str,
    child_id: &str,
    generation: crate::agents::AgentGeneration,
) -> String {
    use crate::agents::{native_definition, ForkStrategy};

    if !is_valid_session_id(parent_id) || !is_valid_session_id(child_id) {
        tracing::warn!(target: "session.store",
            "Refusing to build fork flags: invalid id (parent={parent_id:?} child={child_id:?})");
        return String::new();
    }
    let Some(agent) = native_definition(tool) else {
        return String::new();
    };
    let Some(strategy) = agent.fork_strategy.resolve(generation) else {
        return String::new();
    };
    match strategy {
        ForkStrategy::ClaudeFork => {
            format!("--resume {parent_id} --fork-session --session-id {child_id}")
        }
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
        ForkStrategy::ValueFlag(fork_flag) => format!("{fork_flag} {parent_id}"),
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
    })?;
    wrap_opencode_payload(&payload, working_dir, true)
}

fn wrap_unbound_opencode_yolo_command(
    cmd: &str,
    working_dir: &str,
    overrides: &[(String, String)],
) -> Result<String> {
    let payload = serde_json::to_string(&crate::process::NativeLaunchPayload {
        argv: shell_words::split(cmd)?,
        cwd: working_dir,
        environment: overrides
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect(),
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

/// Resolves the first available candidate binary inside an unpinned container.
fn resolve_unpinned_sandbox_binary(
    agent: &crate::agents::AgentDef<'_>,
    runtime: &crate::containers::RuntimeExecutionSnapshot,
    container: &str,
    environment: &crate::session::environment::DockerExecEnv,
    cwd: &str,
) -> Option<String> {
    resolve_unpinned_sandbox_binary_with_timeout(
        agent,
        runtime,
        container,
        environment,
        cwd,
        std::time::Duration::from_secs(5),
    )
}

fn resolve_unpinned_sandbox_binary_with_timeout(
    agent: &crate::agents::AgentDef<'_>,
    runtime: &crate::containers::RuntimeExecutionSnapshot,
    container: &str,
    environment: &crate::session::environment::DockerExecEnv,
    cwd: &str,
    timeout: std::time::Duration,
) -> Option<String> {
    if agent.fallback_binaries.is_empty() {
        return None;
    }
    let env_file = crate::session::environment::container_env_file(
        environment
            .env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    )
    .ok()?;
    let mut args = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        r#"for bin in "$@"; do command -v "$bin" >/dev/null 2>&1 && { printf '%s' "$bin"; exit 0; }; done; exit 1"#.to_owned(),
        "aoe-sandbox-program".to_owned(),
    ];
    args.extend(agent.candidate_binaries().map(str::to_owned));
    let mut command = runtime.exec_with_env_file(container, cwd, &args, env_file.path());
    command.stdin(std::process::Stdio::null());
    let output = match crate::process::run_with_timeout(&mut command, timeout) {
        Ok(Some(output)) => output,
        Ok(None) => {
            tracing::warn!(
                target: "session.store",
                tool = agent.name,
                container,
                timeout_ms = timeout.as_millis() as u64,
                "timed out resolving sandbox fallback binary; falling back to primary binary"
            );
            return None;
        }
        Err(error) => {
            tracing::warn!(
                target: "session.store",
                tool = agent.name,
                container,
                %error,
                "failed to probe sandbox fallback binary; falling back to primary binary"
            );
            return None;
        }
    };
    if !output.status.success() {
        return None;
    }
    let found = String::from_utf8(output.stdout).ok()?;
    let found = found.trim();
    agent
        .candidate_binaries()
        .find(|candidate| *candidate == found)
        .map(str::to_owned)
}

impl Instance {
    /// The record a launch with no execution leaves for a restart's container stop. Reading the
    /// container's id is best effort: without it the launch goes ahead unrecorded.
    fn record_sandbox_launch(
        &self,
        launch_id: Option<String>,
        runtime: Option<&crate::containers::RuntimeExecutionSnapshot>,
        container_name: Option<&str>,
    ) -> Option<super::SandboxLaunch> {
        let (launch_id, runtime, name) = (launch_id?, runtime?, container_name?);
        match crate::containers::ContainerExecutionSnapshot::capture(runtime.clone(), name) {
            Ok(container) => Some(super::SandboxLaunch {
                launch_id,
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
                Ok(crate::agents::agent_generation_from_help(&help))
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
            .map(|a| !a.matches_binary(&self.command))
            .unwrap_or(true)
    }

    pub fn expects_shell(&self) -> bool {
        crate::tmux::utils::is_shell_command(&self.get_tool_command())
    }

    /// As [`Self::expects_shell`], with the caller's declaration lookup.
    pub(crate) fn expects_shell_with(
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
        let sandboxed = self.is_sandboxed();
        std::borrow::Cow::Borrowed(
            crate::agents::get_agent(&self.tool)
                .or_else(|| {
                    crate::plugin::bundled_agents::definitions()
                        .find(|agent| agent.name == self.tool)
                })
                .map(|a| {
                    if sandboxed {
                        a.binary
                    } else {
                        a.resolved_binary()
                    }
                })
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
    fn resolved_launch_command(&self, selected_binary: Option<&str>) -> Option<String> {
        if !self.command.is_empty() {
            return Some(self.command.clone());
        }
        self.declared_agent()
            .and_then(|declared| declared.contribution().command.clone())
            .or_else(|| {
                let sandboxed = self.is_sandboxed();
                crate::agents::get_agent(&self.tool)
                    .or_else(|| {
                        crate::plugin::bundled_agents::definitions()
                            .find(|agent| agent.name == self.tool)
                    })
                    .map(|agent| {
                        if let Some(bin) = selected_binary {
                            match agent.launch_subcommand {
                                Some(sub) => format!("{} {}", bin, sub),
                                None => bin.to_string(),
                            }
                        } else if sandboxed {
                            agent.primary_launch_base_command()
                        } else {
                            agent.launch_base_command()
                        }
                    })
            })
    }

    /// Whether a Terminal launch resolves a command of its own, rather than the bare-shell
    /// fallback [`Self::get_launch_command`] takes when nothing names one. A blank command
    /// resolves nothing.
    pub(crate) fn terminal_launch_resolves_command(&self) -> bool {
        self.resolved_launch_command(None)
            .is_some_and(|command| !command.trim().is_empty())
    }

    /// Launch command including any agent `launch_subcommand` (e.g.
    /// `kiro-cli chat`). A user command override takes precedence verbatim and
    /// the subcommand is not applied to it. Used when assembling the launch
    /// command so subcommand-scoped flags (yolo, resume) parse correctly.
    pub(super) fn get_launch_command(&self) -> String {
        self.launch_command_with_binary(None)
    }

    fn launch_command_with_binary(&self, selected_binary: Option<&str>) -> String {
        self.resolved_launch_command(selected_binary)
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
    pub(crate) fn terminal_resume_attested(&self) -> bool {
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

    /// The execution to pin, or for an unpinned launch the executable and
    /// routing that keep it on the store its conversation was verified in. An
    /// admitted sandbox has neither: its container already routes to its store.
    fn resolve_launch_routing(&self) -> Result<LaunchRouting> {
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
                    || self.status_agent().is_some()
                    || self.default_selector_agent().is_some()
                    || binding.is_some_and(ConversationBinding::is_known) =>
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
        let prior_probe_failed_sid = self.resume_probe_failed_sid.clone();
        let preparation = (|| -> Result<_> {
            if matches!(self.resume_intent, ResumeIntent::Default) {
                if let Some(observation) = self.capture_freshest_conversation_in(stores) {
                    self.apply_conversation_observation(&observation);
                }
            }
            let validate_target = self.launch_validates_target();
            let managed = !matches!(self.resume_intent, ResumeIntent::Cleared)
                && (self.agent_session_id.is_some()
                    || matches!(
                        self.resume_intent,
                        ResumeIntent::Use(_) | ResumeIntent::Fork { .. }
                    ));
            let mut handoff_prior = None;
            let (execution, unpinned) = self.resolve_launch_routing()?;
            if let Some(execution) = execution.as_ref() {
                handoff_prior = self.hand_off_prime_fork_parent(execution)?;
                if validate_target {
                    self.validate_conversation_target(
                        &execution.binding,
                        execution.target_session_id.as_deref(),
                    )?;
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
                sandbox_launch,
            },
            mut execution,
            canonical_conversation,
        ) = match preparation {
            Ok(prepared) => prepared,
            Err(error) => {
                self.adopt_conversation_state(expected_conversation);
                self.resume_probe_failed_sid = prior_probe_failed_sid;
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
        let require_conversation_publication = execution
            .as_ref()
            .is_some_and(|execution| execution.binding.agent == "opencode")
            && !fork_mints_child
            && self.stored_fork_child().is_some();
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

    /// Whether this launch follows OMP's argv contract, by the predicate
    /// `managed_argument_policy` is keyed on. Only such a launch reads a positional
    /// word as a turn, so only it strips one or owes a replacement.
    pub(crate) fn launches_omp_argv(&self) -> bool {
        self.effective_agent(super::execution::follows_omp_argv_contract)
            .unwrap_or(false)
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
            super::execution::follows_omp_argv_contract(agent)
                .then(|| {
                    crate::session::capture::strip_startup_prompt(
                        &supplied,
                        agent.binary,
                        self.command_delivered_turns.as_deref(),
                    )
                })
                .flatten()
        });
        stripped.flatten().unwrap_or(supplied)
    }

    /// Launch arguments for this launch. `omp` sends a bare word as a turn, so a
    /// positional startup prompt is dropped only when this launch replays the
    /// conversation that already received it. With `extra_args_delivered_turns` set, only
    /// those leading words drop.
    fn launch_extra_args(&self) -> String {
        if !self.launches_omp_argv() || !self.conversation_state().replays_startup_prompt() {
            return self.extra_args.clone();
        }
        let Ok(command) = shell_words::split(&self.get_launch_command()) else {
            return self.extra_args.clone();
        };
        let Some(stripped) = crate::session::capture::strip_startup_messages(
            &command,
            &self.extra_args,
            self.extra_args_delivered_turns.as_deref(),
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
            return declared
                .with_definition(|agent| {
                    self.build_launch_command_for_agent_in(
                        stores,
                        execution,
                        unpinned,
                        expected,
                        Some(agent),
                    )
                })
                .context("invalid agent declaration")?;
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
                    return declared
                        .with_definition(|agent| {
                            self.build_launch_command_for_agent_in(
                                stores,
                                execution,
                                unpinned,
                                expected,
                                Some(agent),
                            )
                        })
                        .context("invalid agent declaration")?;
                }
            }
        }
        let agent = execution
            .and_then(|execution| execution.agent.builtin())
            .or_else(|| self.default_selector_agent());
        self.build_launch_command_for_agent_in(stores, execution, unpinned, expected, agent)
    }

    fn build_launch_command_for_agent_in(
        &mut self,
        stores: CaptureStorage<'_>,
        execution: Option<&super::execution::NativeExecution>,
        unpinned: Option<&UnpinnedCodexLaunch>,
        expected: &mut ConversationState,
        agent: Option<&crate::agents::AgentDef>,
    ) -> Result<LaunchCommandParts> {
        let parts = if self.is_sandboxed() {
            let fallback_container_name = execution
                .is_none()
                .then(|| {
                    self.sandbox_info
                        .as_ref()
                        .map(|sandbox| sandbox.container_name.clone())
                        .context("sandbox_info missing for sandboxed instance")
                })
                .transpose()?;
            let snapshot = execution.and_then(|execution| execution.inputs.container.as_ref());
            let fallback_runtime = execution
                .is_none()
                .then(|| {
                    crate::containers::RuntimeExecutionSnapshot::capture(
                        &crate::containers::get_container_runtime(),
                    )
                })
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
            // A launch with no execution mints its own id, so a restart's container stop can still
            // tell its processes from the container's others.
            let fallback_launch_id = execution
                .is_none()
                .then(|| uuid::Uuid::new_v4().to_string());
            let fallback_environment = if execution.is_none() {
                Some(self.sandbox_launch_environment(
                    agent,
                    identity_extension,
                    &self.effective_profile(),
                    fallback_launch_id.as_deref(),
                    &crate::session::config::repo_config::resolve_config_with_repo(
                        &self.effective_profile(),
                        self.repo_config_path(),
                    )?,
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

            // Resolve fallback binaries inside unpinned containers (e.g. Apple Container) for default commands.
            let selected_sandbox_binary = if execution.is_none() && self.command.is_empty() {
                agent
                    .filter(|a| !a.fallback_binaries.is_empty())
                    .and_then(|agent| {
                        resolve_unpinned_sandbox_binary(
                            agent,
                            runtime,
                            container,
                            env_info,
                            container_cwd,
                        )
                    })
            } else {
                None
            };
            // The guard is about the text the user or declaration wrote, before
            // AoE renders and pins it: quoting AoE adds for a model value or a
            // program path is not a shell construct.
            let supplied = self.launch_base_command(
                self.launch_command_with_binary(selected_sandbox_binary.as_deref()),
            );
            let guarded = appended_flag_invocation(&supplied, &self.extra_args);
            let launch_cmd =
                self.freeze_native_invocation(supplied.clone(), execution, None, launch_context)?;
            let extra_args = self.launch_extra_args();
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
                    fallback_launch_id,
                    fallback_runtime.as_ref(),
                    fallback_container_name.as_deref(),
                ),
            }
        } else {
            let mut result =
                self.build_host_command_in(stores, agent, execution, unpinned, expected)?;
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
        )
    }

    fn build_host_command_in(
        &mut self,
        stores: CaptureStorage<'_>,
        agent: Option<&crate::agents::AgentDef>,
        execution: Option<&super::execution::NativeExecution>,
        unpinned: Option<&UnpinnedCodexLaunch>,
        expected: &mut ConversationState,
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
        )
    }

    fn build_host_command_with_identity_extension_in(
        &mut self,
        stores: CaptureStorage<'_>,
        agent: Option<&crate::agents::AgentDef>,
        identity_extension: Option<&(String, String)>,
        execution: Option<&super::execution::NativeExecution>,
        unpinned: Option<&UnpinnedCodexLaunch>,
        expected: &mut ConversationState,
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
        // Capture the fallback binary once so a concurrent refresh cannot clear it before launch.
        let selected_host_binary = if self.command.is_empty() && execution.is_none() {
            agent
                .filter(|a| !a.fallback_binaries.is_empty())
                .and_then(crate::tmux::probe_agent_discovered_binary)
        } else {
            None
        };
        #[cfg(test)]
        if INVALIDATE_AFTER_HOST_BINARY_SELECT.with(|flag| flag.replace(false)) {
            crate::tmux::invalidate_agent_availability();
        }
        let supplied = self.launch_base_command(if self.command.is_empty() {
            self.launch_command_with_binary(selected_host_binary.as_deref())
        } else {
            self.command.clone()
        });
        let program = execution
            .map(|execution| execution.program.as_path())
            .or_else(|| unpinned.map(|unpinned| unpinned.program.as_path()))
            .and_then(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .or_else(|| {
                parse_launch_command(&supplied).and_then(|parsed| {
                    parsed.words.first().and_then(|word| {
                        Path::new(word)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .map(str::to_owned)
                    })
                })
            });
        let mut env_prefix = self.with_hook_agent(|this, agent| {
            host_launch_env_prefix(profile, &this.id, agent, program.as_deref())
        });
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
                    let extra_args = self.launch_extra_args();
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
                        sandbox_launch: None,
                    })
                }
                None => Ok(LaunchCommandParts {
                    command: None,
                    is_existing: false,
                    omp_capture_plan,
                    fork_mints_child,
                    fork_child_capturable,
                    launch_env: LaunchEnvironment::default(),
                    sandbox_launch: None,
                }),
            }
        } else {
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
            let extra_args = self.launch_extra_args();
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
                sandbox_launch: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentGeneration;
    use crate::session::instance::test_helpers::*;

    /// Installs launch-only declarations whose commands carry shell syntax, so a
    /// declared instruction or YOLO flag would land on the shell.
    fn install_shell_syntax_declarations() {
        let manifest = r#"
id = "acme.shell-syntax"
name = "Shell syntax"
version = "1.0.0"
api_version = 21

[[agent_integrations]]
tool = "zzalpha"
command = "prime-agent | tee log"
[agent_integrations.launch]
instruction_flag = "--prompt={}"

[[agent_integrations]]
tool = "zzbeta"
command = "prime-agent # trailing"
[agent_integrations.launch]
instruction_flag = "--prompt={}"

[[agent_integrations]]
tool = "zzgamma"
command = "prime-agent"
[agent_integrations.launch]
instruction_flag = "--prompt={}"

[[agent_integrations]]
tool = "zzdelta"
command = "prime-agent | tee log"
[agent_integrations.launch.yolo]
kind = "flag"
flag = "--yolo"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--resume"
[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "unsupported"

[[agent_integrations]]
tool = "zzepsilon"
command = "prime-agent"
[agent_integrations.launch.yolo]
kind = "flag"
flag = "--yolo"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--resume"
[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "unsupported"
"#;
        let dir = crate::plugin::plugins_dir()
            .unwrap()
            .join("acme.shell-syntax");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        crate::session::update_config(|config| {
            config.plugins.insert(
                "acme.shell-syntax".into(),
                crate::session::PluginConfig {
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: Vec::new(),
                        env_policy: None,
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        crate::plugin::reload_registry();
    }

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

    /// A packaged (sandboxed) launch appends the configured instruction to the
    /// declared command. That argument is argv for the agent, so a pipeline or a
    /// comment in the declared command must be refused instead of handing the
    /// instruction to the shell; a bare command still receives it.
    #[test]
    #[serial_test::serial]
    fn declared_instruction_requires_a_direct_sandbox_command() {
        let temp = tempfile::tempdir().unwrap();
        // Declared first so it reloads after the app directory is restored.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path().to_path_buf()),
            ("XDG_CONFIG_HOME", temp.path().join(".config")),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_shell_syntax_declarations();
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();

        let declared = |tool: &str, command: &str| {
            let mut inst = Instance::new(tool, project.to_str().unwrap());
            inst.tool = tool.into();
            inst.command = command.into();
            inst.source_profile = "declared-shell".into();
            let mut sandbox = test_sandbox(tool, Some("/workspace/project"));
            sandbox.custom_instruction = Some("hello".into());
            inst.sandbox_info = Some(sandbox);
            inst
        };

        for tool in ["zzalpha", "zzbeta"] {
            let command = crate::plugin::agent_integration::declared_agent(
                crate::plugin::registry(),
                tool,
                std::iter::empty(),
            )
            .expect("the declaration is installed")
            .contribution()
            .command
            .clone()
            .expect("the declaration names its command");
            let mut inst = declared(tool, &command);
            // Host runtimes differ: without the fixture the runtime lookup fails
            // on a runner that has no container runtime, before the append.
            let config = inst.build_container_config_for_test().unwrap();
            let _transport = install_container_transport(temp.path(), tool, &config.volumes);
            let error = match inst.prepare_launch_command(inst.conversation_state()) {
                Err(error) => error,
                Ok(_) => panic!("a shell command must not receive the declared instruction"),
            };
            assert!(
                error
                    .to_string()
                    .contains("reach the shell instead of the agent"),
                "{tool} `{command}`: {error}"
            );
        }

        // The session's extra args are appended before the instruction, so a
        // construct they introduce must not receive it either.
        for extra in ["| tee log", "# trailing", "\\\n# trailing"] {
            let mut inst = declared("zzgamma", "prime-agent");
            inst.extra_args = extra.into();
            let config = inst.build_container_config_for_test().unwrap();
            let _transport = install_container_transport(temp.path(), "zzgamma", &config.volumes);
            let error = match inst.prepare_launch_command(inst.conversation_state()) {
                Err(error) => error,
                Ok(_) => panic!("extra args `{extra}` must not receive the instruction"),
            };
            assert!(
                error
                    .to_string()
                    .contains("instruction flag would reach the shell"),
                "{extra}: {error}"
            );
        }

        // A continuation that joins words without introducing a construct keeps
        // the instruction as argv.
        let mut continued = declared("zzgamma", "prime-agent");
        continued.extra_args = "--fast \\\n--verbose".into();
        let config = continued.build_container_config_for_test().unwrap();
        let _transport = install_container_transport(temp.path(), "zzgamma", &config.volumes);
        let prepared = continued
            .prepare_launch_command(continued.conversation_state())
            .expect("a continued invocation must launch");
        assert!(
            prepared.command.unwrap().contains("--prompt="),
            "a continued command must receive the instruction"
        );

        // YOLO off and a bare command: the instruction is appended as argv. The
        // transport is fixtures so the launch does not depend on a host runtime.
        let mut direct = declared("zzgamma", "prime-agent");
        let config = direct.build_container_config_for_test().unwrap();
        let _transport = install_container_transport(temp.path(), "zzgamma", &config.volumes);
        let prepared = direct
            .prepare_launch_command(direct.conversation_state())
            .expect("a bare declared command must launch");
        assert!(
            prepared.command.unwrap().contains("--prompt="),
            "the direct command must receive the instruction"
        );
    }

    /// A packaged launch of a built-in agent appends the mode flag to a command
    /// AoE rendered itself: `quote_model_value_in_args` quotes a value the shell
    /// would otherwise read as a glob, and pinning may quote the program path.
    /// That rendering is not a shell construct, so the launch must not be refused.
    #[test]
    #[serial_test::serial]
    fn a_rendered_model_value_does_not_refuse_a_sandbox_mode_flag() {
        use super::super::test_helpers::{
            admit_sandbox_fixture, install_container_transport, test_sandbox, tool_instance,
        };

        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut inst = tool_instance("qwen", project.to_str().unwrap());
        inst.sandbox_info = Some(test_sandbox("qwen-rendered", Some("/workspace/project")));
        inst.extra_args = "--model opus[1m]".into();
        inst.yolo_mode = true;
        admit_sandbox_fixture(&inst);
        let config = inst.build_container_config_for_test().unwrap();
        let _transport = install_container_transport(temp.path(), "qwen-rendered", &config.volumes);
        std::fs::copy(
            temp.path().join("native-bin/prime-agent"),
            temp.path().join("native-bin/qwen"),
        )
        .unwrap();

        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .expect("a built-in agent keeps its mode flag in a sandbox");
        let command = prepared.command.unwrap();
        assert!(
            command.contains("--yolo"),
            "the mode flag must be appended: {command}"
        );
    }

    /// The host launch appends the same declaration-derived arguments as the
    /// packaged one, and they are argv for the agent. A pipeline in the declared
    /// command would hand the mode flag to the shell, so the guard holds on the
    /// host path too while a bare command still takes it. Resume flags need no
    /// guard here: a command that hides the agent behind a launcher already
    /// starts fresh instead of injecting a selector.
    #[test]
    #[serial_test::serial]
    fn declared_host_launch_refuses_arguments_the_shell_would_consume() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path().to_path_buf()),
            ("XDG_CONFIG_HOME", temp.path().join(".config")),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_shell_syntax_declarations();
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();

        let declared = |tool: &str| {
            let command = crate::plugin::agent_integration::declared_agent(
                crate::plugin::registry(),
                tool,
                std::iter::empty(),
            )
            .expect("the declaration is installed")
            .contribution()
            .command
            .clone()
            .expect("the declaration names its command");
            let mut inst = Instance::new(tool, project.to_str().unwrap());
            inst.tool = tool.into();
            inst.command = command.clone();
            inst.source_profile = "declared-shell".into();
            (inst, command)
        };

        let (mut piped, command) = declared("zzdelta");
        piped.yolo_mode = true;
        let error = match piped.prepare_launch_command(piped.conversation_state()) {
            Err(error) => error,
            Ok(prepared) => panic!(
                "a host pipeline must not receive the mode flag: {:?}",
                prepared.command
            ),
        };
        assert!(
            error
                .to_string()
                .contains("mode flag would reach the shell"),
            "{command}: {error}"
        );

        let (mut piped, command) = declared("zzdelta");
        piped.set_agent_conversation(Some("4f6f3a52".into()), None, None);
        let prepared = piped
            .prepare_launch_command(piped.conversation_state())
            .expect("a launcher-hidden command launches without a resume selector");
        assert!(
            !prepared.command.unwrap().contains("--resume"),
            "{command} must not receive a resume flag the shell would consume"
        );

        // The session's extra args are appended before the flag, so a construct
        // they introduce is the shell's problem too.
        for extra in ["| tee log", "# trailing", "\\\n# trailing"] {
            let (mut inst, _) = declared("zzepsilon");
            inst.yolo_mode = true;
            inst.extra_args = extra.into();
            let error = match inst.prepare_launch_command(inst.conversation_state()) {
                Err(error) => error,
                Ok(prepared) => panic!(
                    "extra args `{extra}` must not receive the mode flag: {:?}",
                    prepared.command
                ),
            };
            assert!(
                error
                    .to_string()
                    .contains("mode flag would reach the shell"),
                "{extra}: {error}"
            );
        }

        // A continuation that joins words without introducing a construct keeps
        // the flag as argv.
        let (mut continued, _) = declared("zzepsilon");
        continued.yolo_mode = true;
        continued.extra_args = "--fast \\\n--verbose".into();
        let prepared = continued
            .prepare_launch_command(continued.conversation_state())
            .expect("a continued invocation must launch");
        assert!(
            prepared.command.unwrap().contains("--yolo"),
            "a continued command must receive the mode flag"
        );

        let (mut direct, _) = declared("zzepsilon");
        direct.yolo_mode = true;
        let prepared = direct
            .prepare_launch_command(direct.conversation_state())
            .expect("a bare declared command must launch");
        assert!(
            prepared.command.unwrap().contains("--yolo"),
            "the direct command must receive the mode flag"
        );
    }

    /// A legacy row with a blank stored command launches the declaration's
    /// complete command: its assignment and fixed argument are part of the
    /// invocation, not just its binary. A stored command is rendered as written.
    #[test]
    #[serial_test::serial]
    fn a_blank_stored_command_renders_the_declared_command_in_full() {
        let temp = tempfile::tempdir().unwrap();
        // Declared first so it reloads after the app directory is restored.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::test_support::install_omp_takeover("OMP_MODE=plugin omp-next --verbose");
        assert!(crate::agents::get_agent("omp").is_none());

        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        for stored in ["", "OMP_MODE=plugin omp-next --verbose"] {
            let mut inst = Instance::new("omp", project.to_str().unwrap());
            inst.tool = "omp".into();
            inst.command = stored.into();
            let prepared = inst
                .prepare_launch_command(inst.conversation_state())
                .unwrap_or_else(|error| panic!("stored `{stored}`: {error}"));
            let command = prepared.command.expect("a declaration launches");
            assert!(
                command.contains("OMP_MODE=plugin omp-next --verbose"),
                "stored `{stored}`: {command}"
            );
        }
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
    fn tool_command_and_custom_command_detection() {
        // (tool, command, extra_args, tool command, has_custom_command, has_command_override,
        //  expects_shell)
        for (tool, command, extra, want_cmd, custom, overridden, shell) in [
            ("claude", "", "", "claude", false, false, false),
            ("opencode", "", "", "opencode", false, false, false),
            ("codex", "", "", "codex", false, false, false),
            ("gemini", "", "", "gemini", false, false, false),
            ("unknown", "", "", "bash", false, false, true),
            (
                "claude",
                "claude --resume abc123",
                "",
                "claude --resume abc123",
                true,
                true,
                false,
            ),
            ("claude", "claude", "", "claude", false, false, false),
            ("claude", "my-wrapper", "", "my-wrapper", true, true, false),
            ("claude", "bash", "", "bash", true, true, true),
            (
                "unknown_agent",
                "unknown_agent",
                "",
                "unknown_agent",
                true,
                true,
                false,
            ),
            ("claude", "", "--model opus", "claude", true, false, false),
        ] {
            let mut inst = tool_instance(tool, "/tmp/test");
            inst.command = command.to_string();
            inst.extra_args = extra.to_string();
            let label = format!("{tool}/{command}/{extra}");
            assert_eq!(inst.get_tool_command(), want_cmd, "{label}");
            assert_eq!(inst.has_custom_command(), custom, "{label}");
            assert_eq!(inst.has_command_override(), overridden, "{label}");
            assert_eq!(inst.expects_shell(), shell, "{label}");
        }
    }

    /// A plugin taking over `claude` hides the listing, but a stored `claude`
    /// command still runs the native binary rather than a wrapper.
    #[test]
    #[serial_test::serial]
    fn a_retained_native_command_is_no_override_during_a_takeover() {
        let dir = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        crate::session::test_support::install_agent_plugin(
            "aoe.claude",
            "id = \"aoe.claude\"\nname = \"Claude\"\nversion = \"2.0.0\"\napi_version = 28\n[[agent_integrations]]\ntool = \"claude\"\ncommand = \"claude-next\"\n[agent_integrations.launch]\noneshot_flag = \"-p\"\n",
        );
        assert!(crate::agents::get_agent("claude").is_none());

        for (command, overridden) in [("claude", false), ("claude-next", true)] {
            let mut inst = tool_instance("claude", "/tmp/test");
            inst.command = command.to_string();
            assert_eq!(inst.has_command_override(), overridden, "{command}");
        }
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
                build_fork_flags(tool, parent, child, generation),
                expected,
                "{tool}/{generation:?}"
            );
        }
    }

    #[test]
    fn fork_command_places_codex_subcommand_after_binary_and_appends_flags() {
        let mut inst = tool_instance("codex", "/tmp/x");
        inst.agent_session_id = Some("child-ignored".to_string());
        inst.resume_intent = ResumeIntent::Fork {
            from: "parent-1234".to_string(),
        };
        let mut cmd = "codex --some-flag".to_string();
        inst.apply_session_flags(
            &mut cmd,
            crate::agents::get_agent("codex"),
            None,
            &super::execution::AgentLaunchContext::host(
                crate::agents::get_agent("codex"),
                inst.default_selector_agent()
                    .and_then(|agent| inst.host_agent_command(agent, None))
                    .as_ref(),
            ),
            &mut inst.conversation_state(),
        )
        .unwrap();
        assert_eq!(cmd, "codex fork parent-1234 --some-flag");
    }

    /// A store fork adopts a child mid-preparation, and the launch then
    /// revalidates the conversation against the target the execution captured
    /// before the command was built. The adopted child must not read as a target
    /// that changed under the launch, which is what a promoted intent would do.
    #[test]
    fn a_store_fork_keeps_the_parent_as_its_revalidation_target() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let parent = "ses_parent00000000000000000000000";
        let child = "ses_ef71c5686ffedIqGGjtFGLwW1r";

        let mut inst = tool_instance("opencode", "/tmp/test");
        inst.resume_intent = ResumeIntent::Fork {
            from: parent.to_string(),
        };
        inst.resume_binding = Some(crate::session::ConversationBinding {
            session_id: parent.to_string(),
            execution: None,
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });
        inst.agent_session_id = Some(child.to_string());
        inst.agent_session_binding = Some(crate::session::ConversationBinding {
            session_id: child.to_string(),
            execution: None,
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });

        assert_eq!(
            inst.stored_fork_child(),
            Some(child),
            "a second pass opens the adopted child"
        );
        assert_eq!(
            inst.conversation_target().map(|(sid, _, _)| sid),
            Some(parent),
            "the fork target stays the parent, so the post-build revalidation matches"
        );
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
    fn resume_command_uses_validated_executable_anchor() {
        let home = tempfile::tempdir().unwrap();
        let _isolation = crate::session::test_support::isolate_app_dir_at(home.path());
        let profile = "validated-wrapper-anchor";
        crate::session::instance::test_helpers::declare_execution_aliases(
            profile,
            &[("codex-personal", "codex")],
            home.path(),
        );
        let cases = [
            (
                "tab separator",
                "codex",
                "",
                "codex\t--model o3",
                "codex resume SID\t--model o3",
            ),
            (
                "leading whitespace",
                "codex",
                "",
                " \tcodex\t--model o3",
                " \tcodex resume SID\t--model o3",
            ),
            (
                "multiple spaces",
                "codex",
                "",
                "codex   --model o3",
                "codex resume SID   --model o3",
            ),
            (
                "direct alias",
                "codex-personal",
                "codex",
                " \tcodex\t--model o3",
                " \tcodex resume SID\t--model o3",
            ),
        ];
        for (name, tool, detect_as, command, expected) in cases {
            let mut inst = Instance::new(name, "/tmp/x");
            inst.tool = tool.to_string();
            inst.detect_as = detect_as.to_string();
            inst.command = command.to_string();
            inst.agent_session_id = Some("SID".to_string());
            inst.resume_intent = ResumeIntent::Use("SID".to_string());
            let mut cmd = command.to_string();

            assert!(
                inst.apply_session_flags(
                    &mut cmd,
                    inst.resolved_agent(),
                    None,
                    &super::execution::AgentLaunchContext::host(
                        inst.default_selector_agent(),
                        inst.default_selector_agent()
                            .and_then(|agent| inst.host_agent_command(agent, None))
                            .as_ref()
                    ),
                    &mut inst.conversation_state()
                )
                .unwrap(),
                "{name}"
            );
            assert_eq!(cmd, expected, "{name}");
            assert_eq!(
                shell_words::split(&cmd).unwrap(),
                ["codex", "resume", "SID", "--model", "o3"],
                "{name}"
            );
        }

        let mut wrapper = Instance::new("wrapper", "/tmp/x");
        wrapper.source_profile = profile.into();
        wrapper.tool = "codex-personal".to_string();
        wrapper.detect_as = "codex".to_string();
        wrapper.command = "codex-personal".to_string();
        wrapper.agent_session_id = Some("SID".to_string());
        wrapper.resume_intent = ResumeIntent::Use("SID".to_string());
        let mut cmd = wrapper.command.clone();

        assert!(wrapper
            .apply_session_flags(
                &mut cmd,
                wrapper.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    wrapper.default_selector_agent(),
                    wrapper
                        .default_selector_agent()
                        .and_then(|agent| wrapper.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut wrapper.conversation_state()
            )
            .unwrap());
        assert_eq!(cmd, "codex-personal resume SID");

        // A launcher still hides the binary, so the token would reach `ssh`.
        let mut launcher = Instance::new("launcher", "/tmp/x");
        launcher.source_profile = profile.into();
        launcher.tool = "codex-personal".to_string();
        launcher.detect_as = "codex".to_string();
        launcher.command = "ssh -t host codex".to_string();
        launcher.agent_session_id = Some("SID".to_string());
        launcher.resume_intent = ResumeIntent::Use("SID".to_string());
        let mut launcher_cmd = launcher.command.clone();

        assert!(launcher
            .apply_session_flags(
                &mut launcher_cmd,
                launcher.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    launcher.default_selector_agent(),
                    launcher
                        .default_selector_agent()
                        .and_then(|agent| launcher.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut launcher.conversation_state()
            )
            .is_err());
        assert_eq!(launcher_cmd, "ssh -t host codex");
    }

    #[test]
    fn environment_defines_path_only_for_the_assigning_form() {
        // A pass-through entry keeps AoE's own PATH; an assignment can front a different pi.
        assert!(environment_defines_path(&["PATH=/opt/bin".to_string()]));
        assert!(environment_defines_path(&[
            "API_KEY=x".to_string(),
            " PATH =/opt/bin".to_string()
        ]));
        assert!(!environment_defines_path(&["PATH".to_string()]));
        assert!(!environment_defines_path(&["PATHOLOGICAL=1".to_string()]));
        assert!(!environment_defines_path(&[]));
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
    fn host_command_forces_color_only_for_color_sensitive_agents() {
        for (tool, command, needle, forced) in [
            ("antigravity", "", "agy", true),
            ("antigravity", "agy --some-flag", "agy --some-flag", true),
            ("codex", "", "codex", true),
            ("cursor", "", "", false),
        ] {
            let mut inst = tool_instance(tool, "/tmp/test");
            inst.command = command.to_string();
            let cmd = host_command(&mut inst);
            assert!(cmd.contains(needle), "{cmd}");
            for env in [
                "env -u NO_COLOR",
                "TERM=xterm-256color",
                "COLORTERM=truecolor",
            ] {
                assert_eq!(cmd.contains(env), forced, "{tool}: {env}");
            }
        }
    }

    #[test]
    fn selected_agent_args_combines_command_and_extra_last_wins() {
        for (command, extra, expected) in [
            ("", "--agent custom-agent", "custom-agent"),
            ("kiro-cli chat --agent custom-agent", "", "custom-agent"),
            (
                "kiro-cli chat --agent from-command",
                "--agent from-extra",
                "from-extra",
            ),
        ] {
            let mut inst = tool_instance("kiro", "/tmp/test");
            inst.command = command.to_string();
            inst.extra_args = extra.to_string();
            assert_eq!(
                crate::agents::parse_selected_agent(&inst.selected_agent_args(), "--agent")
                    .as_deref(),
                Some(expected)
            );
        }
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

    /// A store explicitly selected through a symlinked `~/.claude` is still exported, and the
    /// selection survives capture; only the implicit default stays unset.
    #[test]
    #[serial_test::serial]
    fn explicit_alias_of_the_default_claude_store_stays_exported() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let _claude = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "claude",
            "#!/bin/sh\nexit 0\n",
        );
        let work = temp.path().join("profiles/work");
        std::fs::create_dir_all(&work).unwrap();
        std::os::unix::fs::symlink(&work, temp.path().join(".claude")).unwrap();
        let work = work.canonicalize().unwrap();
        let declare = |profile: &str, dir: &str| {
            let path =
                crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                format!("[session.agent_config_dir]\nclaude = {dir:?}\n"),
            )
            .unwrap();
        };
        declare("alias", work.to_str().unwrap());
        declare("literal", "~/.claude");
        let sid = "11111111-1111-4111-8111-111111111111";
        let routed = |inst: &Instance| {
            let execution = inst
                .resolve_native_execution(inst.conversation_target())
                .unwrap();
            let routed = execution
                .routing
                .iter()
                .find(|(key, _)| key == "CLAUDE_CONFIG_DIR")
                .and_then(|(_, value)| value.clone())
                .map(std::path::PathBuf::from);
            (routed, execution.binding)
        };
        let capture = |inst: &mut Instance, binding| {
            inst.resume_binding = None;
            inst.resume_intent = ResumeIntent::Default;
            inst.set_agent_conversation(
                Some(sid.into()),
                Some(crate::session::ConversationBinding {
                    session_id: sid.into(),
                    execution: Some(binding),
                    provenance: crate::session::ConversationProvenance::Observed,
                    transcript_path: None,
                }),
                None,
            );
        };

        let literal = temp.path().join(".claude");
        let transcripts =
            work.join("projects")
                .join(crate::session::capture::encode_claude_project_path(
                    &crate::session::capture::canonicalize_or_raw("/tmp").to_string_lossy(),
                ));
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::write(transcripts.join(format!("{sid}.jsonl")), "{}\n").unwrap();
        for (profile, store, expected) in [
            ("undeclared", None, None),
            ("literal", None, None),
            ("alias", None, Some(&work)),
            ("undeclared", Some(&work), Some(&work)),
            ("undeclared", Some(&literal), None),
        ] {
            let mut inst = Instance::new("claude-alias-store", "/tmp");
            inst.source_profile = profile.into();
            if let Some(store) = store {
                inst.resume_binding = Some(inst.asserted_resume_binding(sid, Some(store)).unwrap());
                inst.resume_intent = ResumeIntent::Use(sid.into());
            }
            let (launched, binding) = routed(&inst);
            assert_eq!(
                launched.as_ref(),
                expected,
                "profile={profile} store={store:?}"
            );
            // The next launch resumes from the binding this launch's capture records.
            capture(&mut inst, binding.clone());
            inst.source_profile = "undeclared".into();
            assert_eq!(
                routed(&inst).0.as_ref(),
                expected,
                "profile={profile} store={store:?}"
            );
            // A binding recorded before the export was kept it only while a selector names it.
            capture(
                &mut inst,
                crate::session::ExecutionBinding {
                    exported_default_store: None,
                    ..binding
                },
            );
            inst.source_profile = profile.into();
            let legacy = if store.is_some() { None } else { expected };
            assert_eq!(
                routed(&inst).0.as_ref(),
                legacy,
                "legacy profile={profile} store={store:?}"
            );
        }

        let source = temp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        declare("source", source.to_str().unwrap());
        let mut parent = Instance::new("parent", "/tmp");
        parent.tool = "claude".into();
        parent.source_profile = "source".into();
        let (_, parent_execution) = routed(&parent);
        assert_eq!(parent_execution.exported_default_store, Some(false));
        let parent_sid = "22222222-2222-4222-8222-222222222222";
        let relative = transcripts
            .strip_prefix(&work)
            .unwrap()
            .join(format!("{parent_sid}.jsonl"));
        std::fs::create_dir_all(source.join(relative.parent().unwrap())).unwrap();
        std::fs::write(source.join(&relative), "{}\n").unwrap();
        let mut child = Instance::new("fork", "/tmp");
        child.tool = "claude".into();
        child.source_profile = "alias".into();
        child.agent_session_id = Some("33333333-3333-4333-8333-333333333333".into());
        child.resume_intent = ResumeIntent::Fork {
            from: parent_sid.into(),
        };
        child.resume_binding = Some(crate::session::ConversationBinding {
            session_id: parent_sid.into(),
            execution: Some(parent_execution),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });
        crate::session::conversation_carry::carry_fork_parent(&mut child).unwrap();
        assert_eq!(routed(&child).0, Some(work.clone()));
        assert_eq!(
            std::fs::read_to_string(work.join(&relative)).unwrap(),
            "{}\n"
        );
        assert_eq!(
            std::fs::read_to_string(source.join(&relative)).unwrap(),
            "{}\n"
        );
        assert_eq!(
            child.agent_session_id.as_deref(),
            Some("33333333-3333-4333-8333-333333333333")
        );
        assert!(matches!(&child.resume_intent, ResumeIntent::Fork { from } if from == parent_sid));
    }

    /// The container's SessionStart writer must publish the leaf a sandboxed launch reads (#5960),
    /// with or without an execution, and a launch's own leaf outranks a plain one.
    #[test]
    #[serial_test::serial]
    fn sandboxed_claude_sidecar_reaches_its_launch() {
        use std::io::Write;
        if which::which("jq").is_err() {
            eprintln!("skipping: jq not on PATH");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        // Its own hook base, never the per-user one.
        let (_hooks, _, _hook_tmp) = crate::hooks::test_support::BaseGuard::ready();
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let profile = "sandbox-sidecar-leaf";
        super::super::test_helpers::declare_execution_aliases(
            profile,
            &[("claude", "claude")],
            temp.path(),
        );
        let mut inst = Instance::new("claude-sidecar", project.to_str().unwrap());
        inst.tool = "claude".into();
        inst.command = "claude".into();
        inst.source_profile = profile.into();
        inst.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "fixture".into(),
            container_name: "claude-sidecar".into(),
            extra_env: None,
            custom_instruction: None,
            container_workdir: Some("/workspace/project".into()),
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            workspace_root_identity: None,
        });
        let config = inst.build_container_config_for_test().unwrap();
        let _transport = super::super::test_helpers::install_container_transport(
            temp.path(),
            "claude-sidecar",
            &config.volumes,
        );
        std::fs::copy(
            temp.path().join("native-bin/prime-agent"),
            temp.path().join("native-bin/claude"),
        )
        .unwrap();
        let execution = inst.resolve_native_execution(None).unwrap();
        let source = execution
            .routing
            .iter()
            .find(|(key, _)| key == crate::hooks::SESSION_SOURCE_ENV)
            .and_then(|(_, value)| value.clone())
            .expect("a sandboxed launch exports its source");
        let active = super::super::execution::ActiveExecution {
            launch_id: execution.inputs.launch_id.clone(),
            binding: execution.binding.clone(),
            capture: execution.capture.clone(),
            container: execution.inputs.container.clone(),
            container_cwd: None,
        };
        let mounted = config
            .volumes
            .iter()
            .find(|mount| {
                mount
                    .container_path
                    .starts_with(crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER)
            })
            .expect("hook dir is bind-mounted");
        let host_base = std::path::Path::new(&mounted.host_path).parent().unwrap();
        let writer = crate::hooks::hook_command_session_id(
            crate::hooks::HookInstallTarget::Sandbox,
            crate::agents::HookIdentityField::SessionId,
            None,
        )
        .replace(
            crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER,
            host_base.to_str().unwrap(),
        );
        let write = |source: Option<&str>, sid: &str| {
            let mut command = std::process::Command::new("sh");
            command
                .args(["-c", &writer])
                .env("AOE_INSTANCE_ID", &inst.id)
                .env_remove(crate::hooks::SESSION_SOURCE_ENV)
                .env_remove("AOE_AGENT_BIN")
                .stdin(std::process::Stdio::piped());
            if let Some(source) = source {
                command.env(crate::hooks::SESSION_SOURCE_ENV, source);
            }
            let mut child = command.spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(format!(r#"{{"session_id":"{sid}"}}"#).as_bytes())
                .unwrap();
            assert!(child.wait().unwrap().success());
        };
        let leaves = || {
            let mut leaves: Vec<String> = std::fs::read_dir(host_base.join(&inst.id))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            leaves.sort();
            leaves
        };
        // A launch without an execution exports an id of its own as #5858's restart marker.
        let launch = super::super::SandboxLaunch {
            launch_id: "5f0e1d2c-3b4a-4968-8776-655443322110".into(),
            container: execution.inputs.container.clone().unwrap(),
        };
        let marker = launch.launch_id.as_str();
        let minted = "22222222-2222-4222-8222-222222222222";
        let older = "33333333-3333-4333-8333-333333333333";
        // (case, the writes in order as (source, id), the leaves left, the row's records, what it reads)
        for (case, writes, want_leaves, (row_execution, row_launch), want) in [
            (
                "execution",
                vec![(Some(source.as_str()), minted)],
                vec![format!("session_id.{source}")],
                (Some(&active), None),
                minted,
            ),
            (
                "execution-less",
                vec![(Some(marker), minted)],
                vec![format!("session_id.{marker}")],
                (None, Some(&launch)),
                minted,
            ),
            // A pane whose hook predates the launch leaf still writes the plain one.
            (
                "plain-fallback",
                vec![(None, minted)],
                vec!["session_id".to_owned()],
                (None, Some(&launch)),
                minted,
            ),
            (
                "launch-leaf-wins",
                vec![(None, older), (Some(marker), minted)],
                vec!["session_id".to_owned(), format!("session_id.{marker}")],
                (None, Some(&launch)),
                minted,
            ),
        ] {
            let _ = std::fs::remove_dir_all(host_base.join(&inst.id));
            for (source, sid) in writes {
                write(source, sid);
            }
            assert_eq!(leaves(), want_leaves, "{case}");
            let observed = super::super::execution::hook_session_observation(
                &inst.id,
                row_execution,
                row_launch,
                None,
            );
            assert_eq!(
                observed.map(|observation| observation.sid).as_deref(),
                Some(want),
                "{case}"
            );
        }
        crate::hooks::cleanup_hook_status_dir(&inst.id);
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
        assert_eq!(custom.launch_extra_args(), "haiku");
        // A command whose last word is a consumed value leaves no pending option,
        // so the message here is still a message.
        let mut consumed = custom.clone();
        consumed.command = "omp --system-prompt --model".into();
        consumed.extra_args = "'Reply with exactly: ok'".into();
        assert_eq!(consumed.launch_extra_args(), "");
        // A trailing optional value does not swallow the next option's own value.
        let mut planned = custom.clone();
        planned.command = "omp --plan".into();
        planned.extra_args = "--model haiku 'Reply with exactly: ok'".into();
        assert_eq!(planned.launch_extra_args(), "--model haiku");
        let mut replaced = custom.clone();
        replaced.extra_args_delivered_turns = Some(Vec::new());
        assert_eq!(
            replaced.launch_extra_args(),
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
                explicit.launch_extra_args(),
                "haiku 'Reply with exactly: ok'",
                "{intent:?}"
            );
            // Once the one-shot fork is consumed, the restart strips it.
            explicit.resume_intent = ResumeIntent::Default;
            assert_eq!(explicit.launch_extra_args(), "haiku");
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

    fn prepared_launch(row: &Instance) -> PreparedLaunch {
        let mut row = row.clone();
        row.prepare_launch_command(row.conversation_state())
            .expect("a conversation migration left unattributed must resume")
    }

    /// A recorded store outranks `session.agent_config_dir`, so repointing the
    /// entry switches the account for new sessions only. The launch has to say
    /// so, or the edit is indistinguishable from doing nothing.
    #[test]
    #[serial_test::serial]
    fn a_recorded_claude_store_overrides_a_repointed_agent_config_dir() {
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
        let project = home.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let profile = crate::session::config::effective_profile("");
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
        let sid = "11111111-2222-3333-4444-555555555555";
        let declare = |store: &str| {
            for root in [store, "source", "destination"] {
                std::fs::create_dir_all(home.join(root)).unwrap();
            }
            std::fs::write(
                app.join("config.toml"),
                format!("[session.agent_config_dir]\nclaude = \"~/{store}\"\n"),
            )
            .unwrap();
        };
        let instance = || {
            let mut inst = Instance::new("claude-store", project.to_str().unwrap());
            inst.tool = "claude".into();
            inst.command = "claude".into();
            inst.source_profile = profile.clone();
            inst
        };
        let resumed = |inst: &mut Instance, execution: crate::session::ExecutionBinding| {
            let binding = crate::session::ConversationBinding {
                session_id: sid.into(),
                provenance: crate::session::ConversationProvenance::Asserted,
                transcript_path: None,
                execution: Some(execution),
            };
            inst.agent_session_id = Some(sid.into());
            inst.agent_session_binding = Some(binding.clone());
            inst.resume_intent = crate::session::ResumeIntent::Default;
            let capture = crate::session::test_support::LogCapture::start();
            let prepared = inst
                .prepare_launch_command(inst.conversation_state())
                .unwrap();
            (prepared, capture.contents())
        };

        // The first launch attests the store the entry names.
        declare("source");
        let attested = instance().resolve_native_execution(None).unwrap();
        assert_eq!(
            attested.binding.stores[0],
            home.join("source").canonicalize().unwrap()
        );

        // A real transcript in the recorded store, so the launch takes the
        // resume path rather than starting a fresh conversation. Claude looks
        // it up under the canonical working directory, not the stored one.
        let transcript = home
            .join("source/projects")
            .join(crate::session::capture::encode_claude_project_path(
                &crate::session::capture::canonicalize_or_raw(project.to_str().unwrap())
                    .to_string_lossy(),
            ))
            .join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "conversation\n").unwrap();

        // Repointing the entry moves a targetless launch, so the divergence
        // below is the recorded binding holding the store, not a stale config.
        declare("destination");
        let configured = home.join("destination").canonicalize().unwrap();
        assert_eq!(
            instance()
                .resolve_native_execution(None)
                .unwrap()
                .binding
                .stores[0],
            configured
        );

        let (prepared, log) = resumed(&mut instance(), attested.binding.clone());
        assert!(
            prepared
                .command
                .as_deref()
                .is_some_and(|command| command.contains(&format!("--resume {sid}"))),
            "the conversation must still resume, in its recorded store"
        );
        let source = crate::session::instance::test_helpers::path_identity(&home.join("source"));
        assert_eq!(
            prepared.execution.as_ref().unwrap().binding.stores.first(),
            Some(&source),
            "the recorded store outranks the repointed entry"
        );
        // The resolver reports nothing itself: a restart resolves twice, so
        // the launch is the only place that may emit.
        assert_eq!(
            prepared.execution.as_ref().unwrap().store_override.as_ref(),
            Some(&(
                source.clone(),
                crate::session::instance::test_helpers::path_identity(&home.join("destination")),
                "agent_config_dir"
            )),
            "the launch must name the store a new session would use and where it came from"
        );
        assert!(
            !log.contains("launch_store="),
            "resolution must stay silent so a restart cannot warn twice: {log}"
        );

        // Keyed on level, target and structured fields, not prose, so a
        // reword cannot disarm them and a downgrade cannot hide the line.
        let capture = crate::session::test_support::LogCapture::start();
        let reporter = instance();
        let reporting_id = reporter.id.clone();
        reporter.report_store_override(prepared.execution.as_ref());
        let line = capture.contents();
        for expected in [
            "WARN session.store:".to_string(),
            // The line names the session that is reporting, so assert it on
            // the instance that reports rather than on the one resolved.
            format!("session={reporting_id}"),
            format!("launch_store={}", source.display()),
            format!(
                "new_session_store={}",
                crate::session::instance::test_helpers::path_identity(&home.join("destination"))
                    .display()
            ),
            "new_session_store_source=agent_config_dir".to_string(),
        ] {
            assert!(line.contains(&expected), "{expected} missing from: {line}");
        }

        // A selector that cannot be resolved must not fail a launch the
        // recorded store already decides, so the resume still goes through
        // and nothing is reported.
        let broken = home.join("broken");
        std::os::unix::fs::symlink(home.join("absent"), &broken).unwrap();
        std::fs::write(
            app.join("config.toml"),
            "[session.agent_config_dir]\nclaude = \"~/broken\"\n",
        )
        .unwrap();
        let (unresolved, _) = resumed(&mut instance(), attested.binding.clone());
        assert!(
            unresolved
                .command
                .as_deref()
                .is_some_and(|command| command.contains(&format!("--resume {sid}"))),
            "a dangling selector must not block a recorded-store resume"
        );
        // It is still a divergence, and the one a user can act on: the
        // launch is not on the store they wrote, so report that spelling.
        let reported = unresolved
            .execution
            .as_ref()
            .and_then(|execution| execution.store_override.as_ref())
            .expect("an unresolvable selector is still a divergence")
            .clone();
        assert_eq!(reported.2, "agent_config_dir");
        assert!(
            reported.1.to_string_lossy().ends_with("broken"),
            "the report must name the spelling the user wrote: {reported:?}"
        );

        // The other side of that bargain: with nothing recorded the selector
        // does choose the root, so an unresolvable one must still refuse.
        let bare = instance();
        let refusal = match bare.resolve_native_execution(None) {
            Err(refusal) => refusal,
            Ok(_) => panic!("an unresolvable selector must refuse a launch it decides"),
        };
        let refusal = format!("{refusal:#}");
        // The path, not the wording: it is this test's own input, and it is
        // what a discarded error chain would take with it. Asserting the
        // refusal's phrasing would couple this to a message in execution.rs
        // that #4154 deliberately stopped freezing.
        assert!(
            refusal.contains(&*broken.to_string_lossy()),
            "the refusal must keep the cause, which names the path: {refusal}"
        );

        // Same declaration as the recorded store: the common launch stays quiet.
        declare("source");
        let (uncontested, _) = resumed(&mut instance(), attested.binding.clone());
        assert!(
            uncontested
                .execution
                .as_ref()
                .and_then(|execution| execution.store_override.as_ref())
                .is_none(),
            "an uncontested store must not be reported"
        );

        // A second spelling of the same directory is not a divergence: the
        // entry is a symlink onto the store the conversation already uses.
        let aliased = home.join("link");
        std::os::unix::fs::symlink(&source, &aliased).unwrap();
        declare("link");
        let (spelled, _) = resumed(&mut instance(), attested.binding.clone());
        assert!(
            spelled
                .execution
                .as_ref()
                .and_then(|execution| execution.store_override.as_ref())
                .is_none(),
            "a symlinked spelling of the recorded store must not be reported"
        );

        // The other two sources, which the guide tells a reader to key on:
        // the session environment, then the default with nothing declared.
        std::fs::write(app.join("config.toml"), "[session]\n").unwrap();
        let env = EnvGuard::set(&[("CLAUDE_CONFIG_DIR", home.join("source"))]);
        let (unreported, _) = resumed(&mut instance(), attested.binding.clone());
        assert!(
            unreported
                .execution
                .as_ref()
                .and_then(|execution| execution.store_override.as_ref())
                .is_none(),
            "the environment naming the recorded store is not a divergence"
        );
        drop(env);
        let other = home.join("elsewhere");
        std::fs::create_dir_all(&other).unwrap();
        let env = EnvGuard::set(&[("CLAUDE_CONFIG_DIR", &other)]);
        let (from_env, _) = resumed(&mut instance(), attested.binding.clone());
        assert_eq!(
            from_env
                .execution
                .as_ref()
                .and_then(|execution| execution.store_override.as_ref()),
            Some(&(
                crate::session::instance::test_helpers::path_identity(&source),
                crate::session::instance::test_helpers::path_identity(&other),
                "environment"
            )),
            "a session environment store must be named as the source"
        );
        drop(env);
        // The session environment baselines on the process environment, so the
        // default tier needs the variable removed, not merely undeclared.
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let (from_default, _) = resumed(&mut instance(), attested.binding.clone());
        assert_eq!(
            from_default
                .execution
                .as_ref()
                .and_then(|execution| execution.store_override.as_ref()),
            Some(&(
                crate::session::instance::test_helpers::path_identity(&source),
                crate::session::instance::test_helpers::path_identity(&home.join(".claude")),
                "default"
            )),
            "with no declaration and no environment the default store is the source"
        );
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

    /// After `--` the flag would be a second positional, not the option.
    #[test]
    #[serial_test::serial]
    fn codex_no_daemon_flag_lands_before_an_argument_terminator() {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp_home.path());
        let _namespace = owned_codex_namespace(temp_home.path());
        let project = temp_home.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        crate::agents::forget_agent_help_for_test();
        let _codex = crate::session::test_support::install_login_shell_path_command(
            temp_home.path(),
            "codex",
            "#!/bin/sh\ncase \"$1\" in --help) echo '      --no-daemon  Run without the daemon';; esac\nexit 0\n",
        );
        let codex = tool_instance("codex", project.to_str().unwrap());
        let path = temp_home.path().join("bin/codex");
        let program = shell_escape(path.to_str().unwrap());
        let mut command = format!("AOE_PREFIX_TEST='a b' {program} -- 'fix the build'");
        insert_no_daemon_flag(
            &mut command,
            crate::agents::get_agent("codex").unwrap(),
            &path,
            &std::process::Command::new(&path),
        );
        let parsed = parse_launch_command(&command).unwrap();
        assert_eq!(
            parsed.assignments,
            [("AOE_PREFIX_TEST".into(), "a b".into())]
        );
        assert_eq!(&parsed.words[1..], ["--no-daemon", "--", "fix the build"]);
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
        let execution = codex.resolve_native_execution(None).unwrap();
        // Test insertion policy, not admission of managed user arguments after `--`.
        let program = shell_escape(execution.program.to_str().unwrap());
        let mut command = format!("{program} -- 'fix the build'");
        apply_no_daemon_flag(
            &mut command,
            execution.agent.builtin(),
            &codex,
            Some(&execution),
            None,
        );
        let words = shell_words::split(&command).unwrap();
        let terminator = words.iter().position(|w| w == "--").unwrap();
        let flag = words.iter().position(|w| w == "--no-daemon").unwrap();
        assert!(flag < terminator, "{words:?}");
        assert_eq!(&words[terminator..], ["--", "fix the build"], "{words:?}");

        let mut command = format!("{program} -- --no-daemon");
        apply_no_daemon_flag(
            &mut command,
            execution.agent.builtin(),
            &codex,
            Some(&execution),
            None,
        );
        let words = shell_words::split(&command).unwrap();
        let terminator = words.iter().position(|w| w == "--").unwrap();
        assert_eq!(
            words.iter().filter(|w| *w == "--no-daemon").count(),
            2,
            "a positional --no-daemon is not the option: {words:?}"
        );
        assert!(
            words[..terminator].iter().any(|w| w == "--no-daemon"),
            "{words:?}"
        );
    }

    /// `--no-daemon` belongs to the TUI, `resume` and `fork`; other subcommands reject it.
    #[test]
    #[serial_test::serial]
    fn codex_no_daemon_flag_is_withheld_from_subcommands_that_reject_it() {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp_home.path());
        let project = temp_home.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        crate::agents::forget_agent_help_for_test();
        let _codex = crate::session::test_support::install_login_shell_path_command(
            temp_home.path(),
            "codex",
            "#!/bin/sh\ncase \"$1\" in --help) echo '      --no-daemon  Run without the daemon';; esac\nexit 0\n",
        );
        let agent = crate::agents::get_agent("codex").unwrap();
        let mut command = std::process::Command::new(which::which("codex").unwrap());
        command
            .current_dir(&project)
            .env_clear()
            .envs(std::env::vars_os());

        for (extra_args, injected) in [
            ("", true),
            ("-m o3", true),
            ("resume --last", true),
            ("fork --last", true),
            ("resume 019a1b2c-0000-7000-8000-000000000000 review", true),
            ("resume review", true),
            ("fork --last exec", true),
            ("resume --last --remote ws://localhost:9000", false),
            ("-- 'review'", true),
            ("-C agents", true),
            ("--cd review", true),
            ("-m o3 -C agents resume --last", true),
            ("-i a.png b.png resume --last", true),
            ("-i a.png review", true),
            ("hello", true),
            ("hello exec 'fix the build'", false),
            ("hello review", false),
            ("-i first.png second.png -m o3 exec 'fix the build'", false),
            ("-C agents exec 'fix the build'", false),
            ("--remote ws://localhost:9000", false),
            ("--remote=ws://localhost:9000", false),
            ("cloud-tasks list", false),
            ("execpolicy check x", false),
            ("tcp-tunnel", false),
            ("exec 'fix the build'", false),
            ("-m o3 exec 'fix the build'", false),
            ("agents", false),
            ("review", false),
            ("mcp list", false),
        ] {
            let words = shell_words::split(extra_args).unwrap();
            let options_end = words
                .iter()
                .position(|word| word == "--")
                .unwrap_or(words.len());
            assert_eq!(
                agent
                    .supported_no_daemon_flag(&command, &words[..options_end])
                    .is_some(),
                injected,
                "extra_args {extra_args:?}"
            );
        }
    }

    /// The pane runs the launch through a login shell, so the executable probed for the flag must
    /// be the one that runs even when the shell's startup files put another install first.
    #[test]
    #[serial_test::serial]
    fn codex_no_daemon_runs_the_probed_install_despite_a_login_shell_path() {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp_home.path());
        let _namespace = owned_codex_namespace(temp_home.path());
        let project = temp_home.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let ran = temp_home.path().join("ran");
        let install = |dir: &str, help: &str| {
            let dir = temp_home.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("codex");
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\ncase \"$1\" in --help) printf '%s\\n' {};; *) echo \"{}: $*\" > {};; esac\nexit 0\n",
                    shell_escape(help),
                    dir.display(),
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
        std::fs::write(
            temp_home.path().join(".profile"),
            format!(
                "export PATH={}:$PATH\n",
                shell_escape(login.to_str().unwrap())
            ),
        )
        .unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("PATH", format!("{}:/usr/bin:/bin", probed.display())),
            ("SHELL", "/bin/sh".to_string()),
        ]);
        crate::agents::forget_agent_help_for_test();
        let mut codex = tool_instance("codex", project.to_str().unwrap());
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

        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .env("HOME", temp_home.path())
            .env("PATH", format!("{}:/usr/bin:/bin", probed.display()))
            .stdin(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "{command}");
        let ran = std::fs::read_to_string(&ran).unwrap();
        let (install, args) = ran.trim().split_once(": ").unwrap();
        assert_eq!(install, probed.to_str().unwrap(), "{command}");
        let words = shell_words::split(args).unwrap();
        assert_eq!(
            words.iter().filter(|word| *word == "--no-daemon").count(),
            1,
            "{command}"
        );
        let sqlite = format!(
            "sqlite_home={}",
            temp_home
                .path()
                .join(".codex")
                .canonicalize()
                .unwrap()
                .display()
        );
        assert!(
            words.iter().any(|word| word == &sqlite),
            "native namespace must reach the selected program: {ran}"
        );
    }

    /// Each case starts from a launch that is named, then changes one thing that must keep the
    /// title off the launch line.
    #[test]
    #[serial_test::serial]
    fn the_agent_name_is_withheld_where_it_would_not_land_as_a_name() {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp_home.path());
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let project = temp_home.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let probed = temp_home.path().join("probed");
        let _claude = install_claude_help_stub(temp_home.path(), CLAUDE_HELP_WITH_NAME, &probed);

        type Case = (&'static str, fn(&mut Instance));
        let cases: &[Case] = &[
            ("a generated title", |inst| {
                inst.first_launch_names_agent = false
            }),
            ("a resumed conversation", |inst| {
                let sid = inst
                    .agent_session_id
                    .clone()
                    .expect("the baseline pinned an id");
                seed_claude_transcript(inst, &sid)
            }),
            ("a command override", |inst| {
                inst.command = "ssh -t host claude".into()
            }),
            ("an argument terminator", |inst| {
                inst.extra_args = "--".into()
            }),
            ("-n in the arguments", |inst| {
                inst.extra_args = "-n mine".into()
            }),
            ("--name in the arguments", |inst| {
                inst.extra_args = "--name mine".into()
            }),
            ("--name= in the arguments", |inst| {
                inst.extra_args = "--name=mine".into()
            }),
            ("a flag-shaped title", |inst| {
                inst.title = "--dry-run notes".into()
            }),
        ];
        for (case, change) in cases {
            let mut claude = tool_instance("claude", project.to_str().unwrap());
            claude.title = "night shift".to_string();
            claude.first_launch_names_agent = true;
            set_name_agent_session(&claude, true);
            assert!(
                attested_host_command(&mut claude).contains("--name"),
                "{case}: the baseline is named"
            );
            change(&mut claude);
            let command = attested_host_command(&mut claude);
            if *case == "a resumed conversation" {
                assert!(command.contains("--resume"), "{case}: {command}");
            }
            assert_eq!(
                command.matches("--name").count(),
                claude.extra_args.matches("--name").count(),
                "{case}: only the user's own --name may remain: {command}"
            );
        }

        let mut claude = tool_instance("claude", project.to_str().unwrap());
        claude.title = "night shift".to_string();
        claude.first_launch_names_agent = true;
        let command = host_command(&mut claude);
        assert!(
            !command.contains("--name"),
            "without an attested execution the pane may run another install: {command}"
        );

        let _older =
            install_claude_help_stub(temp_home.path(), "  -r, --resume [value]  Resume", &probed);
        let command = attested_host_command(&mut claude);
        assert!(
            !command.contains("--name"),
            "an install whose --help lacks the flag would reject it: {command}"
        );
    }

    /// A sandboxed launch execs the container's agent, which the host probe does not speak for.
    #[test]
    #[serial_test::serial]
    fn a_sandboxed_launch_carries_no_agent_name() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let profile = "sandbox-agent-name";
        super::super::test_helpers::declare_execution_aliases(
            profile,
            &[("claude", "claude")],
            temp.path(),
        );
        let mut inst = Instance::new("claude-sandbox", project.to_str().unwrap());
        inst.tool = "claude".into();
        inst.command = "claude".into();
        inst.source_profile = profile.into();
        inst.title = "night shift".into();
        inst.first_launch_names_agent = true;
        set_name_agent_session(&inst, true);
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

        let command = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap()
            .command
            .expect("a sandboxed launch command");
        assert!(
            command.contains("--session-id"),
            "the session flags were applied, so the launch line was really built: {command}"
        );
        assert!(!command.contains("--name"), "{command}");
    }

    /// After a daemon restart, `DISCOVERED_AGENT_BINARIES` is cold. Launching a
    /// host Cursor session when `cursor-agent` exists only on the login-shell
    /// PATH must probe before building the launch command so it runs
    /// `cursor-agent` rather than falling back to `agent`.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn cold_cache_cursor_launch_probes_login_shell_fallback_binary() {
        if crate::tmux::tests::run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();

        let login_bin = temp.path().join("login-bin");
        std::fs::create_dir_all(&login_bin).unwrap();
        let cursor_agent = login_bin.join("cursor-agent");
        std::fs::write(&cursor_agent, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&cursor_agent, std::fs::Permissions::from_mode(0o755)).unwrap();

        let shell_bin = temp.path().join("shell-bin");
        std::fs::create_dir_all(&shell_bin).unwrap();
        let login_shell = shell_bin.join("login-shell");
        std::fs::write(
            &login_shell,
            format!(
                "#!/bin/sh\nexport PATH={}:$PATH\nexec /bin/sh -c \"$2\"\n",
                shell_escape(login_bin.to_str().unwrap())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&login_shell, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Daemon PATH has neither `agent` nor `cursor-agent`; only the login shell has `cursor-agent`.
        let _env = EnvGuard::set(&[
            ("PATH", "/usr/bin:/bin"),
            ("SHELL", login_shell.to_str().unwrap()),
        ]);
        let memo = crate::tmux::AgentAvailabilityGuard::capture();
        memo.clear();

        let mut inst = tool_instance("cursor", project.to_str().unwrap());
        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .expect("cold-cache cursor launch should succeed");
        assert!(
            prepared.execution.is_none(),
            "login-shell-only cursor-agent should take the unmanaged host branch"
        );
        let command = prepared.command.expect("host launch command");
        assert!(
            command.contains("cursor-agent"),
            "expected cold-cache launch to resolve cursor-agent: {command}"
        );
        assert!(
            !command.contains("exec env agent\n") && !command.ends_with(" agent"),
            "launch must not fall back to bare `agent`: {command}"
        );
    }

    /// When the daemon PATH and the session's prepared PATH select different
    /// Cursor binaries (`agent` vs `cursor-agent`), host hook identity metadata
    /// (`AOE_AGENT_PROGRAM`) must follow the pinned launch executable.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn host_cursor_hook_identity_aligns_with_selected_pane_path_binary() {
        if crate::tmux::tests::run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();

        let daemon_bin = temp.path().join("daemon-bin");
        let pane_bin = temp.path().join("pane-bin");
        std::fs::create_dir_all(&daemon_bin).unwrap();
        std::fs::create_dir_all(&pane_bin).unwrap();
        let install = |dir: &std::path::Path, name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        // Case 1: Daemon PATH has `agent`, pane PATH has only `cursor-agent`.
        let daemon_agent = install(&daemon_bin, "agent");
        let pane_cursor_agent = install(&pane_bin, "cursor-agent");
        let _env = EnvGuard::set(&[("PATH", format!("{}:/usr/bin:/bin", daemon_bin.display()))]);
        write_profile_environment(
            "cursor-pane-fallback",
            &format!("PATH={}:/usr/bin:/bin", pane_bin.display()),
        );
        let mut inst = tool_instance("cursor", project.to_str().unwrap());
        inst.source_profile = "cursor-pane-fallback".into();
        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .expect("pane PATH cursor-agent launch should succeed");
        assert_eq!(
            prepared.execution.as_ref().map(|e| e.program.as_path()),
            Some(pane_cursor_agent.as_path())
        );
        let command = prepared.command.expect("host command");
        assert!(
            command.contains(&format!(
                "AOE_AGENT_PROGRAM={}",
                shell_escape("cursor-agent")
            )),
            "hook identity must name the pinned cursor-agent binary: {command}"
        );

        // Case 2: Daemon PATH has only `cursor-agent`, pane PATH has `agent`.
        std::fs::remove_file(&daemon_agent).unwrap();
        std::fs::remove_file(&pane_cursor_agent).unwrap();
        let _daemon_cursor_agent = install(&daemon_bin, "cursor-agent");
        let pane_agent = install(&pane_bin, "agent");
        let mut inst = tool_instance("cursor", project.to_str().unwrap());
        inst.source_profile = "cursor-pane-fallback".into();
        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .expect("pane PATH primary agent launch should succeed");
        assert_eq!(
            prepared.execution.as_ref().map(|e| e.program.as_path()),
            Some(pane_agent.as_path())
        );
        let command = prepared.command.expect("host command");
        assert!(
            !command.contains("AOE_AGENT_PROGRAM="),
            "hook identity must omit AOE_AGENT_PROGRAM when pinned binary is primary agent: {command}"
        );
    }

    /// Clearing availability discovery between fallback selection and command /
    /// hook construction (e.g. a concurrent Recheck) must not cause a
    /// login-shell-only `cursor-agent` launch to fall back to missing `agent`.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn cursor_fallback_selection_survives_concurrent_refresh_during_launch_prep() {
        if crate::tmux::tests::run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();

        let login_bin = temp.path().join("login-bin");
        std::fs::create_dir_all(&login_bin).unwrap();
        let cursor_agent = login_bin.join("cursor-agent");
        std::fs::write(&cursor_agent, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&cursor_agent, std::fs::Permissions::from_mode(0o755)).unwrap();

        let shell_bin = temp.path().join("shell-bin");
        std::fs::create_dir_all(&shell_bin).unwrap();
        let login_shell = shell_bin.join("login-shell");
        std::fs::write(
            &login_shell,
            format!(
                "#!/bin/sh\nexport PATH={}:$PATH\nexec /bin/sh -c \"$2\"\n",
                shell_escape(login_bin.to_str().unwrap())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&login_shell, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _env = EnvGuard::set(&[
            ("PATH", "/usr/bin:/bin"),
            ("SHELL", login_shell.to_str().unwrap()),
        ]);
        let memo = crate::tmux::AgentAvailabilityGuard::capture();
        memo.clear();

        INVALIDATE_AFTER_HOST_BINARY_SELECT.with(|flag| flag.set(true));
        let mut inst = tool_instance("cursor", project.to_str().unwrap());
        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .expect("launch should keep selected cursor-agent across refresh");
        assert!(
            crate::tmux::discovered_agent_binary("cursor").is_none(),
            "precondition: refresh cleared discovery between selection and use"
        );
        let command = prepared.command.expect("host launch command");
        assert!(
            command.contains(&format!(
                "AOE_AGENT_PROGRAM={}",
                shell_escape("cursor-agent")
            )),
            "hook identity must keep selected cursor-agent: {command}"
        );
        assert!(
            command.contains("cursor-agent\n") || command.contains("cursor-agent '"),
            "launch command must keep selected cursor-agent: {command}"
        );
    }

    /// Fresh Apple Container launches skip pinned native execution; implicit
    /// Cursor launches must still resolve `cursor-agent` inside the container
    /// when `agent` is absent, prefer `agent` when present, and preserve
    /// explicit user commands verbatim.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn apple_container_fresh_cursor_launch_resolves_fallback_and_preserves_explicit_command() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime =
                crate::session::config::ContainerRuntimeName::AppleContainer;
        })
        .unwrap();

        let project = temp.path().join("project");
        let host_bin = temp.path().join("host-bin");
        let container_bin = temp.path().join("container-bin");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&host_bin).unwrap();
        std::fs::create_dir_all(&container_bin).unwrap();

        let make_exec = |path: &std::path::Path, content: &str| {
            std::fs::write(path, content).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        make_exec(&container_bin.join("cursor-agent"), "#!/bin/sh\nexit 0\n");
        make_exec(
            &host_bin.join("container"),
            &format!(
                "#!/bin/sh\ncmd=\"$1\"; shift\nif [ \"$cmd\" = inspect ]; then\n  printf '[{{\"id\":\"apple-cursor\",\"configuration\":{{\"id\":\"apple-cursor\",\"mounts\":[]}}}}]'\n  exit 0\nfi\nif [ \"$cmd\" = exec ]; then\n  while [ $# -gt 0 ]; do\n    case \"$1\" in\n      -w|--env-file|-e) shift 2 ;;\n      -*) shift ;;\n      *) shift; break ;;\n    esac\n  done\n  PATH={}:/usr/bin:/bin exec \"$@\"\nfi\nexit 1\n",
                shell_escape(container_bin.to_str().unwrap())
            ),
        );
        let _env = EnvGuard::set(&[("PATH", format!("{}:/usr/bin:/bin", host_bin.display()))]);

        let new_apple_cursor = || {
            let mut inst = tool_instance("cursor", project.to_str().unwrap());
            inst.sandbox_info = Some(super::super::test_helpers::test_sandbox(
                "apple-cursor",
                Some("/workspace"),
            ));
            inst
        };

        // 1. Only `cursor-agent` exists in the container -> launches `cursor-agent`.
        let mut inst = new_apple_cursor();
        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .expect("fresh Apple Container Cursor launch should resolve cursor-agent");
        let command = prepared.command.expect("sandbox launch command");
        assert!(
            command.contains("cursor-agent"),
            "expected cursor-agent in Apple Container launch command: {command}"
        );

        // 2. Both `agent` and `cursor-agent` exist in the container -> prefers `agent`.
        make_exec(&container_bin.join("agent"), "#!/bin/sh\nexit 0\n");
        let mut inst = new_apple_cursor();
        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .expect("fresh Apple Container Cursor launch should prefer agent");
        let command = prepared.command.expect("sandbox launch command");
        assert!(
            !command.contains("cursor-agent"),
            "expected primary agent instead of cursor-agent: {command}"
        );

        // 3. Explicit custom command is preserved verbatim.
        std::fs::remove_file(container_bin.join("agent")).unwrap();
        let mut inst = new_apple_cursor();
        inst.command = "custom-cursor --flag".into();
        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .expect("explicit command in Apple Container should be preserved");
        let command = prepared.command.expect("sandbox launch command");
        assert!(
            command.contains("custom-cursor --flag") && !command.contains("cursor-agent"),
            "expected explicit command preserved verbatim: {command}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_unpinned_sandbox_binary_logs_warning_on_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let slow_runtime = temp.path().join("slow-container");
        std::fs::write(&slow_runtime, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&slow_runtime, std::fs::Permissions::from_mode(0o755)).unwrap();

        let runtime = crate::containers::RuntimeExecutionSnapshot {
            kind: crate::session::ContainerRuntimeName::AppleContainer,
            program: slow_runtime,
            cwd: temp.path().to_path_buf(),
            endpoint: String::new(),
            local_mounts: true,
            routing: Vec::new(),
            global_arguments: Vec::new(),
        };
        let environment = crate::session::environment::DockerExecEnv {
            docker_args: String::new(),
            env: Vec::new(),
        };
        let cursor = crate::agents::get_agent("cursor").unwrap();
        let capture = crate::session::test_support::LogCapture::start();

        let resolved = resolve_unpinned_sandbox_binary_with_timeout(
            cursor,
            &runtime,
            "slow-cursor",
            &environment,
            "/workspace",
            std::time::Duration::from_millis(50),
        );
        assert!(resolved.is_none());

        let logs = capture.contents();
        assert!(
            logs.contains("WARN session.store:")
                && logs.contains("timed out resolving sandbox fallback binary"),
            "expected timeout warning in logs, got: {logs}"
        );
    }
}
