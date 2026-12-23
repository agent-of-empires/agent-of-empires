//! Store-affecting OMP CLI flags and shell-syntax screening of `extra_args`.

use super::*;

/// Store-affecting OMP flags extracted from AoE's extra argument string.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OmpCliCaptureOptions {
    pub profile: Option<String>,
    pub session_dir: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
}

impl OmpCliCaptureOptions {
    /// Parses shell words, refusing constructs that could obscure store-affecting
    /// argv. Store flags are last-wins like OMP. A declared value option consumes its next word,
    /// so a flag-shaped value is not read as a store or capture flag.
    pub(crate) fn parse(extra_args: &str, declared: &DeclaredOptions) -> Result<Self> {
        const STORE_FLAGS: [(&str, &str); 3] = [
            ("--cwd", "a directory"),
            ("--profile", "a profile name"),
            ("--session-dir", "a directory"),
        ];
        let shell_words = inspect_shell_syntax(extra_args)?;
        let argv = shell_words::split(extra_args).context("Invalid OMP extra_args quoting")?;
        anyhow::ensure!(
            shell_words.len() == argv.len(),
            "Invalid OMP extra_args tokenization"
        );
        let mut parsed = Self::default();
        let mut index = 0;
        while index < argv.len() {
            let arg = &argv[index];
            if shell_words[index].unquoted_glob && !expansion_cannot_produce_flag(arg) {
                anyhow::bail!("OMP extra_args contains an ambiguous shell expansion");
            }
            if arg == "--" {
                break;
            }
            if arg == "--no-session" || arg.starts_with("--no-session=") {
                anyhow::bail!("OMP --no-session disables breadcrumb capture");
            }
            let store_flag = STORE_FLAGS.iter().find_map(|(flag, what)| {
                let inline = arg.strip_prefix(flag)?;
                match inline.strip_prefix('=') {
                    Some(value) => Some((*flag, *what, Some(value))),
                    None => inline.is_empty().then_some((*flag, *what, None)),
                }
            });
            if let Some((flag, what, inline)) = store_flag {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        if shell_words
                            .get(index + 1)
                            .is_some_and(|word| word.unquoted_tilde || word.unquoted_glob)
                        {
                            anyhow::bail!("OMP {flag} contains an opaque shell expansion");
                        }
                        index += 1;
                        argv.get(index)
                            .map(String::as_str)
                            .filter(|value| flag != "--profile" || !value.starts_with('-'))
                            .unwrap_or_default()
                    }
                };
                anyhow::ensure!(!value.is_empty(), "OMP {flag} requires {what}");
                match flag {
                    "--cwd" => parsed.cwd = Some(PathBuf::from(value)),
                    "--profile" => parsed.profile = Some(value.to_string()),
                    _ => parsed.session_dir = Some(PathBuf::from(value)),
                }
                index += 1;
                continue;
            }
            let consumes_next =
                omp_flag_takes_value(arg, argv.get(index + 1).map(String::as_str), declared);
            if consumes_next
                && shell_words
                    .get(index + 1)
                    .is_some_and(|word| word.unquoted_glob)
                && argv
                    .get(index + 1)
                    .is_some_and(|value| !expansion_cannot_produce_flag(value))
            {
                anyhow::bail!("OMP extra_args contains an ambiguous shell expansion");
            }
            index += if consumes_next { 2 } else { 1 };
        }
        Ok(parsed)
    }
}

/// Drops the positional messages OMP sends as turns. A relaunch of a conversation
/// that already received them would deliver the prompt again.
///
/// `command` is the stored launch command these arguments extend, so both sides
/// are parsed as one argument list: a trailing option takes the first word here
/// as its value (`omp --model` + `haiku 'hi'`), unless that word is flag-shaped
/// and the option does not accept one (`omp --plan` + `--model haiku 'hi'`, where
/// `--model` keeps its own value).
///
/// `delivered` lists the leading appended messages the conversation already received:
/// `None` drops every message, `Some` drops only those and keeps the rest.
///
/// `None` for the return means the argv could not be read, so the caller keeps it verbatim.
/// Everything after `--` is a message, matching `OmpCliCaptureOptions::parse`; with `delivered`
/// it is kept, as is every appended word after a `--` in `command`.
pub fn strip_startup_messages(
    command: &[String],
    extra_args: &str,
    delivered: Option<&[String]>,
    declared: &DeclaredOptions,
) -> Option<String> {
    let words = inspect_shell_syntax(extra_args).ok()?;
    let argv = shell_words::split(extra_args).ok()?;
    if words.len() != argv.len() {
        return None;
    }
    let boundary = command.len();
    let mut kept: Vec<&str> = Vec::new();
    let mut pending: Option<&str> = None;
    let mut position = 0;
    let mut index = 0;
    while index < boundary + argv.len() {
        let (word, raw) = boundary_word(command, extra_args, &argv, &words, index);
        if let Some(flag) = pending {
            pending = None;
            if omp_flag_takes_value(flag, Some(word), declared) {
                if index >= boundary {
                    kept.push(raw);
                }
                index += 1;
                continue;
            }
        }
        if word == "--" {
            if delivered.is_none() {
                break;
            }
            kept.extend(
                words[index.saturating_sub(boundary)..]
                    .iter()
                    .map(|word| &extra_args[word.start..word.end]),
            );
            break;
        }
        if !word.starts_with('-') || word == "-" {
            if index >= boundary {
                if !is_delivered(delivered, position, word) {
                    kept.push(raw);
                }
                position += 1;
            }
            index += 1;
            continue;
        }
        if index >= boundary {
            kept.push(raw);
        }
        pending = Some(word);
        index += 1;
    }
    Some(kept.join(" "))
}

/// `command` with the positional messages `program` reads as turns removed, keeping the
/// assignment prefix, the program word, every option and every option value with its
/// original quoting.
///
/// A stored command can carry the prompt itself (`omp --model haiku 'review this'`), which
/// `strip_startup_messages` never sees because it only rewrites the appended arguments.
/// Positional words are dropped wherever they sit after the program, so
/// `omp 'hello' --thinking high` keeps its flag and loses the turn.
///
/// The program word matches by file name, so a declaration with a path-valued command
/// (`/opt/bin/omp`) is the same agent as `omp`.
///
/// `delivered` lists the leading messages the conversation already received: `None` drops every
/// message, `Some` drops only those and keeps the rest, along with everything after `--`.
///
/// `None` for the return means the argv could not be read, or the program word is not
/// `program`: a wrapper (`env FOO=1 omp 'hi'`) hides the agent's own argv, so the caller keeps
/// it verbatim rather than guess which of the wrapper's words are messages.
pub fn strip_startup_prompt(
    command: &str,
    program: &str,
    delivered: Option<&[String]>,
    declared: &DeclaredOptions,
) -> Option<String> {
    let words = inspect_shell_syntax(command).ok()?;
    let argv = shell_words::split(command).ok()?;
    if words.len() != argv.len() || argv.is_empty() {
        return None;
    }
    let raw = |index: usize| &command[words[index].start..words[index].end];
    let mut program_word = 0;
    while argv
        .get(program_word)
        .is_some_and(|word| is_assignment(word))
    {
        program_word += 1;
    }
    let word = argv.get(program_word)?;
    if program_name(word) != program_name(program) {
        return None;
    }
    let mut kept: Vec<&str> = (0..=program_word).map(raw).collect();
    let mut pending: Option<&str> = None;
    let mut position = 0;
    let mut index = program_word + 1;
    while index < argv.len() {
        let word = argv[index].as_str();
        if let Some(flag) = pending {
            pending = None;
            if omp_flag_takes_value(flag, Some(word), declared) {
                kept.push(raw(index));
                index += 1;
                continue;
            }
        }
        if word == "--" {
            if delivered.is_some() {
                kept.extend((index..argv.len()).map(raw));
            }
            break;
        }
        if word.starts_with('-') && word != "-" {
            kept.push(raw(index));
            pending = Some(word);
        } else {
            if !is_delivered(delivered, position, word) {
                kept.push(raw(index));
            }
            position += 1;
        }
        index += 1;
    }
    Some(kept.join(" "))
}

/// The options a plugin declares for this agent, which the legacy flag tables do not know.
#[derive(Clone, Default)]
pub struct DeclaredOptions {
    pub switches: Vec<String>,
    pub value_options: Vec<String>,
}

impl DeclaredOptions {
    fn lists(list: &[String], flag: &str) -> bool {
        list.iter().any(|declared| declared == flag)
    }
}

/// The two halves that make up a launch's argv: the stored command and the arguments appended
/// to it.
pub(crate) type LaunchText<'a> = (&'a str, &'a str);

type LaunchTurns = (Vec<String>, Vec<String>);

/// The startup turns a launch sent, recorded when it ran so a later declaration change cannot
/// reinterpret them.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LaunchedTurns {
    pub command: Vec<String>,
    pub extra_args: Vec<String>,
}

/// How restart reads the outgoing launch: from what it recorded, else by classifying its text
/// under the options of the agent that ran it.
#[derive(Clone, Copy)]
pub enum PreviousLaunch<'a> {
    Recorded(&'a LaunchedTurns),
    Declared(&'a DeclaredOptions),
}

/// The startup turns of a launch, as `launched_startup_turns` records them. `None` means the
/// argv could not be read.
pub fn launched_startup_turns(
    command: &str,
    extra_args: &str,
    declared: &DeclaredOptions,
) -> Option<LaunchedTurns> {
    let (command, extra_args) = launch_startup_turns(command, extra_args, declared)?;
    Some(LaunchedTurns {
        command,
        extra_args,
    })
}

/// `previous` is read as `reading` says, and `candidate` against `declared`, the table of the
/// agent that will launch it, so neither a tool swap nor a later declaration update changes
/// what the outgoing launch counted as delivered.
fn joined_turns(
    previous: LaunchText<'_>,
    reading: PreviousLaunch<'_>,
    candidate: LaunchText<'_>,
    declared: &DeclaredOptions,
) -> Option<(LaunchTurns, LaunchTurns)> {
    let before = match reading {
        PreviousLaunch::Recorded(turns) => (turns.command.clone(), turns.extra_args.clone()),
        PreviousLaunch::Declared(options) => launch_startup_turns(previous.0, previous.1, options)?,
    };
    Some((
        before,
        launch_startup_turns(candidate.0, candidate.1, declared)?,
    ))
}

/// Whether `candidate` supplies a startup turn `previous` did not, which only the new launch
/// can deliver.
///
/// Each half is read against its launch's other half, so an option the command leaves pending
/// still owns the first appended word. A restart that only edits how the launch runs
/// (`--model haiku 'fix it'` to `--model sonnet 'fix it'`) keeps the same turn, so the
/// relaunch still drops the one the conversation already received. An unreadable launch falls
/// back to comparing the text, which keeps the turn.
pub fn replaces_startup_turn(
    previous: LaunchText<'_>,
    previous_declared: PreviousLaunch<'_>,
    candidate: LaunchText<'_>,
    declared: &DeclaredOptions,
) -> bool {
    match joined_turns(previous, previous_declared, candidate, declared) {
        Some(((before_command, before_extra), (after_command, after_extra))) => !before_command
            .iter()
            .chain(&before_extra)
            .eq(after_command.iter().chain(&after_extra)),
        None => previous != candidate,
    }
}

/// The leading turns of each half of `candidate` the conversation already received from
/// `previous`, as `(extra_args, command)`.
///
/// The turns of each launch are joined command first, and the common leading run of the two
/// lists is delivered; every turn from the first new one onward is sent. `None` means the half's
/// own turns did not change, so every turn it holds is dropped. Those turns are then credited to
/// that half alone, so a command that repeats one of them still sends it. `Some(vec![])` drops
/// none, which is also what a half whose text changed gets when either launch can't be read.
pub fn delivered_startup_turns(
    previous: LaunchText<'_>,
    previous_declared: PreviousLaunch<'_>,
    candidate: LaunchText<'_>,
    declared: &DeclaredOptions,
) -> (Option<Vec<String>>, Option<Vec<String>>) {
    let Some(((before_command, before_extra), (after_command, after_extra))) =
        joined_turns(previous, previous_declared, candidate, declared)
    else {
        return (
            (previous.1 != candidate.1).then(Vec::new),
            (previous.0 != candidate.0).then(Vec::new),
        );
    };
    let mut shared = before_command
        .iter()
        .chain(&before_extra)
        .zip(after_command.iter().chain(&after_extra))
        .take_while(|(before, after)| before == after)
        .count();
    let extra_unchanged = before_extra == after_extra;
    if extra_unchanged {
        shared = shared.min(before_command.len());
    }
    let command_share = after_command[..shared.min(after_command.len())].to_vec();
    let extra_share = after_extra[..shared.saturating_sub(after_command.len())].to_vec();
    (
        (!extra_unchanged).then_some(extra_share),
        (before_command != after_command).then_some(command_share),
    )
}

/// Whether the positional `word`, the `position`th of its half, is a turn the conversation
/// already received. A word that does not match what was delivered there is kept, so a turn the
/// user supplied is never dropped.
fn is_delivered(delivered: Option<&[String]>, position: usize, word: &str) -> bool {
    delivered.is_none_or(|words| words.get(position).map(String::as_str) == Some(word))
}

/// The startup turns each half of a launch contributes, as `(command, extra_args)`.
///
/// Both halves are read as one argv, so an option the command leaves pending still owns the
/// first appended word, but each turn is reported against the half it was written in.
///
/// `None` means the argv could not be read.
fn launch_startup_turns(
    command: &str,
    extra_args: &str,
    declared: &DeclaredOptions,
) -> Option<(Vec<String>, Vec<String>)> {
    let mut argv = split_argv(command)?;
    let mut program = 0;
    while argv.get(program).is_some_and(|word| is_assignment(word)) {
        program += 1;
    }
    argv.get(program)?;
    let boundary = argv.len();
    argv.extend(split_argv(extra_args)?);
    Some(positional_turns(&argv, program + 1, boundary, declared))
}

fn split_argv(text: &str) -> Option<Vec<String>> {
    let words = inspect_shell_syntax(text).ok()?;
    let argv = shell_words::split(text).ok()?;
    (words.len() == argv.len()).then_some(argv)
}

/// The positional words of `argv` from `first`, read with the same grammar as
/// `strip_startup_messages`, split into the words written before `boundary` (the command) and
/// the appended arguments. Everything after `--` is a message.
fn positional_turns(
    argv: &[String],
    first: usize,
    boundary: usize,
    declared: &DeclaredOptions,
) -> (Vec<String>, Vec<String>) {
    let mut indices = Vec::new();
    let mut pending: Option<&str> = None;
    let mut index = first;
    while index < argv.len() {
        let word = argv[index].as_str();
        if let Some(flag) = pending {
            pending = None;
            if omp_flag_takes_value(flag, Some(word), declared) {
                index += 1;
                continue;
            }
        }
        if word == "--" {
            indices.extend(index + 1..argv.len());
            break;
        }
        if word.starts_with('-') && word != "-" {
            pending = Some(word);
        } else {
            indices.push(index);
        }
        index += 1;
    }
    let mut command = Vec::new();
    let mut extra = Vec::new();
    for index in indices {
        let turn = argv[index].clone();
        if index < boundary {
            command.push(turn);
        } else {
            extra.push(turn);
        }
    }
    (command, extra)
}

/// The executable name a command word or a declared command names, without its directory.
fn program_name(word: &str) -> Option<&str> {
    let name = std::path::Path::new(word).file_name()?.to_str()?;
    (!name.is_empty()).then_some(name)
}

/// A leading `NAME=value` the launch shell applies without becoming the program word.
fn is_assignment(word: &str) -> bool {
    let Some((key, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The word at `index` of the launch command followed by the extra arguments,
/// as its decoded token and as the text to write back: extra words keep their
/// original quoting, so a quoted `"--model"` is still recognized as an option.
fn boundary_word<'a>(
    command: &'a [String],
    extra_args: &'a str,
    argv: &'a [String],
    words: &[ShellWordInspection],
    index: usize,
) -> (&'a str, &'a str) {
    match command.get(index) {
        Some(word) => (word.as_str(), word.as_str()),
        None => {
            let offset = index - command.len();
            let inspected = &words[offset];
            (&argv[offset], &extra_args[inspected.start..inspected.end])
        }
    }
}

/// Whether `flag` takes the next word as its value, including the store flags
/// `OmpCliCaptureOptions::parse` consumes unconditionally: reading a flag-shaped
/// value as an option would leave the message behind it in the relaunch.
pub(super) fn omp_flag_takes_value(
    flag: &str,
    next: Option<&str>,
    declared: &DeclaredOptions,
) -> bool {
    match flag {
        _ if DeclaredOptions::lists(&declared.switches, flag) => false,
        _ if DeclaredOptions::lists(&declared.value_options, flag) => next.is_some(),
        "--cwd" | "--session-dir" => next.is_some(),
        "--profile" => next.is_some_and(|value| !value.starts_with('-')),
        _ => omp_flag_consumes_next(flag, next),
    }
}

/// Rejects `--api-key`, which would persist in the pane's start command and argv.
pub fn reject_omp_secret_args(extra_args: &str) -> Result<()> {
    // Expansions first: `--api-key$EMPTY` only becomes `--api-key` in the launch shell.
    inspect_shell_syntax(extra_args)?;
    let argv = shell_words::split(extra_args).context("Invalid OMP extra_args quoting")?;
    anyhow::ensure!(
        !argv
            .iter()
            .any(|arg| arg == "--api-key" || arg.starts_with("--api-key=")),
        "OMP --api-key is not allowed in extra_args; configure the provider API key through the environment"
    );
    Ok(())
}

/// Whether `flag` takes the next word as its value (OMP 18.16.0 CLI).
/// Deliberately fail-open: store flags are matched before this runs and all
/// start with `-`, which an unknown flag never swallows. New store-affecting
/// flags belong in `OmpCliCaptureOptions::parse`, not here.
///
/// The tables follow the managed OMP argument policy, including the `--model`/
/// `-m` pair and `--verbose`, so a launch that policy accepts is rewritten by
/// the same grammar that accepted it.
pub(super) fn omp_flag_consumes_next(flag: &str, next: Option<&str>) -> bool {
    let Some(next) = next else {
        return false;
    };
    if omp_flag_has_optional_value(flag) {
        return !next.starts_with('-') && !next.is_empty();
    }
    if STRING_FLAGS.contains(&flag) {
        return true;
    }
    flag.starts_with("--")
        && !flag.contains('=')
        && !VALUELESS_FLAGS.contains(&flag)
        && !next.starts_with('-')
}

/// The `--resume`-style flags: OMP reopens a conversation, or falls back to a picker when the
/// value is omitted.
pub const OMP_RESUME_STYLE_FLAGS: [&str; 4] = ["--resume", "-r", "--session", "--restore"];

/// Flags whose value is optional.
fn omp_flag_has_optional_value(flag: &str) -> bool {
    flag == "--plan" || OMP_RESUME_STYLE_FLAGS.contains(&flag)
}

const STRING_FLAGS: &[&str] = &[
    "--config",
    "--add-dir",
    "--mode",
    "--fork",
    "--provider",
    "--model",
    "-m",
    "--smol",
    "--slow",
    "--prewalk-into",
    "--plan-yolo-into",
    "--max-time",
    "--service-tier",
    "--api-key",
    "--system-prompt",
    "--append-system-prompt",
    "--provider-session-id",
    "--prompt-cache-key",
    "--models",
    "--tools",
    "--thinking",
    "--export",
    "--hook",
    "--extension",
    "-e",
    "--plugin-dir",
    "--skills",
    "--approval-mode",
    "--trusted-extension",
    "--alias",
    "--goal",
    "--system-prompt-template",
    "--warn-cost",
    "--max-cost",
];

const VALUELESS_FLAGS: &[&str] = &[
    "--help",
    "--version",
    "--allow-home",
    "-c",
    "--continue",
    "--from-claude",
    "--from-codex",
    "--no-tools",
    "--no-lsp",
    "--no-pty",
    "--hide-thinking",
    "--advisor",
    "--prewalk",
    "--no-prewalk",
    "--plan-yolo",
    "--print",
    "--print-thoughts",
    "--no-extensions",
    "--no-skills",
    "--no-rules",
    "--no-title",
    "--auto-approve",
    "--yolo",
    "--dangerously-skip-permissions",
    "--verbose",
    "--no-ui",
    "--wait-async",
    "--external-thinking",
    "--no-context-files",
];

#[derive(Default)]
pub(super) struct ShellWordInspection {
    /// Byte range of the word in the input, so a caller can keep its own quoting.
    pub start: usize,
    pub(super) end: usize,
    unquoted_tilde: bool,
    unquoted_glob: bool,
}

pub(super) fn inspect_shell_syntax(input: &str) -> Result<Vec<ShellWordInspection>> {
    let mut quote = None;
    let mut escaped = false;
    let mut in_word = false;
    let mut word = ShellWordInspection::default();
    let mut words = Vec::new();
    for (index, byte) in input.bytes().enumerate() {
        if !in_word && !matches!(byte, b' ' | b'\t') {
            word.start = index;
        }
        if escaped {
            escaped = false;
            in_word = true;
            continue;
        }
        match quote {
            Some(b'\'') => {
                if byte == b'\'' {
                    quote = None;
                }
            }
            Some(b'"') => {
                if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quote = None;
                } else if matches!(byte, b'$' | b'`') {
                    anyhow::bail!("OMP extra_args contains opaque shell syntax");
                }
            }
            Some(_) => anyhow::bail!("OMP extra_args contains opaque shell syntax"),
            None => match byte {
                b' ' | b'\t' => {
                    if in_word {
                        word.end = index;
                        words.push(word);
                        in_word = false;
                        word = ShellWordInspection::default();
                    }
                }
                b'\\' => {
                    escaped = true;
                    in_word = true;
                }
                b'\'' | b'"' => {
                    quote = Some(byte);
                    in_word = true;
                }
                b'~' if !in_word => {
                    word.unquoted_tilde = true;
                    in_word = true;
                }
                b'*' | b'?' | b'[' | b'{' | b'}' => {
                    word.unquoted_glob = true;
                    in_word = true;
                }
                b'$' | b'`' | b';' | b'|' | b'&' | b'<' | b'>' | b'(' | b')' | b'#' | b'\n'
                | b'\r' => anyhow::bail!("OMP extra_args contains opaque shell syntax"),
                _ => in_word = true,
            },
        }
    }
    if in_word {
        word.end = input.len();
        words.push(word);
    }
    Ok(words)
}

pub(super) fn expansion_cannot_produce_flag(word: &str) -> bool {
    word.as_bytes()
        .first()
        .is_some_and(|byte| !matches!(byte, b'-' | b'*' | b'?' | b'[' | b'{' | b'}'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declared_switch_does_not_swallow_the_turn_after_it() {
        let command = "omp --custom 'hi'";
        assert_eq!(
            strip_startup_prompt(command, "omp", None, &DeclaredOptions::default()).as_deref(),
            Some("omp --custom 'hi'")
        );
        assert_eq!(
            strip_startup_prompt(
                command,
                "omp",
                None,
                &DeclaredOptions {
                    switches: vec!["--custom".into()],
                    value_options: vec![]
                }
            )
            .as_deref(),
            Some("omp --custom")
        );
        // A declared value option keeps its value, even a short one the legacy table lacks.
        let declared = DeclaredOptions {
            value_options: vec!["-t".into()],
            ..Default::default()
        };
        assert_eq!(
            strip_startup_prompt("omp -t config 'hi'", "omp", None, &declared).as_deref(),
            Some("omp -t config")
        );
    }

    #[test]
    fn a_stored_command_drops_its_turns_and_keeps_its_program_options_and_assignments() {
        for (command, expected) in [
            ("omp", "omp"),
            ("omp 'review this patch'", "omp"),
            ("omp --model haiku 'review this patch'", "omp --model haiku"),
            // A quoted option word keeps its quoting, as in the appended arguments.
            (
                "omp \"--model\" 'haiku value' 'hi'",
                "omp \"--model\" 'haiku value'",
            ),
            ("omp --yolo", "omp --yolo"),
            // A turn keeps its position relative to the flags around it.
            ("omp 'hello' --thinking high", "omp --thinking high"),
            // An assignment prefix and the program word are the launch, not turns.
            ("TOKEN=local omp", "TOKEN=local omp"),
            ("TOKEN=local omp 'hi'", "TOKEN=local omp"),
            ("TOKEN=local omp --yolo 'hi'", "TOKEN=local omp --yolo"),
            ("omp -- 'hi'", "omp"),
        ] {
            assert_eq!(
                strip_startup_prompt(command, "omp", None, &DeclaredOptions::default()).as_deref(),
                Some(expected),
                "{command}"
            );
        }
        // A path-valued declaration command is the same program as its bare name.
        for program in ["/opt/bin/omp", "omp"] {
            assert_eq!(
                strip_startup_prompt(
                    "/opt/bin/omp --yolo 'review this'",
                    program,
                    None,
                    &DeclaredOptions::default()
                )
                .as_deref(),
                Some("/opt/bin/omp --yolo"),
                "{program}"
            );
        }
        for unchanged in [
            // Opaque argv is left verbatim rather than guessed at.
            "omp --model $MODEL 'hi'",
            // A wrapper hides the agent's own argv, so nothing is rewritten: the
            // executable must never be mistaken for a message.
            "env FOO=1 omp",
            "env FOO=1 omp 'hi'",
            "env FOO=1 omp --yolo 'hi'",
            // Another program is not this agent's argv either.
            "wrapper --yolo 'hi'",
        ] {
            assert_eq!(
                strip_startup_prompt(unchanged, "omp", None, &DeclaredOptions::default()),
                None,
                "{unchanged}"
            );
        }
    }

    /// Only a new turn is owed to a conversation that already received one, so a restart that
    /// edits how the launch runs keeps the turn it delivered while a restart that supplies or
    /// edits a turn keeps its own.
    #[test]
    fn a_restart_replaces_a_turn_only_when_its_turns_change() {
        for (command, previous, candidate, replaced) in [
            (
                "omp",
                "--model haiku 'fix the parser'",
                "--model sonnet 'fix the parser'",
                false,
            ),
            ("omp", "--model haiku", "--model haiku --yolo", false),
            (
                "omp",
                "--model haiku 'fix the parser'",
                "--model haiku",
                true,
            ),
            (
                "omp",
                "--model haiku",
                "--model haiku 'fix the parser'",
                true,
            ),
            (
                "omp",
                "--model haiku 'fix the parser'",
                "--model haiku 'fix the lexer'",
                true,
            ),
            ("omp", "--yolo", "--yolo 'review this patch'", true),
            ("omp", "-- 'reply ok'", "-- 'reply ok'", false),
            // A command that leaves an option pending owns the first appended word, so
            // replacing that word replaces the flag's value, not a turn.
            ("omp --model", "haiku 'fix it'", "sonnet 'fix it'", false),
            ("omp --model", "haiku", "haiku 'fix it'", true),
            // An unreadable value is compared as text, which keeps the turn.
            ("omp", "--model $MODEL 'hi'", "--model $MODEL 'hi'", false),
            ("omp", "--model $MODEL 'hi'", "--model $MODEL 'there'", true),
        ] {
            assert_eq!(
                replaces_startup_turn(
                    (command, previous),
                    PreviousLaunch::Declared(&DeclaredOptions::default()),
                    (command, candidate),
                    &DeclaredOptions::default()
                ),
                replaced,
                "{command} + {previous} -> {candidate}"
            );
        }
        for (extra_args, previous, candidate, replaced) in [
            (
                "--model haiku 'fix it'",
                "omp --model haiku 'fix it'",
                "omp --model sonnet 'fix it'",
                false,
            ),
            ("", "omp --yolo", "omp 'fix it'", true),
            (
                "--model haiku 'fix it'",
                "/opt/bin/omp --model haiku 'fix it'",
                "omp --model haiku 'fix it'",
                false,
            ),
        ] {
            assert_eq!(
                replaces_startup_turn(
                    (previous, extra_args),
                    PreviousLaunch::Declared(&DeclaredOptions::default()),
                    (candidate, extra_args),
                    &DeclaredOptions::default()
                ),
                replaced,
                "{previous} -> {candidate} + {extra_args}"
            );
        }
    }

    #[test]
    fn a_relaunch_drops_only_the_turns_the_outgoing_launch_delivered() {
        let rows: [(&str, LaunchText, LaunchText, LaunchText); 16] = [
            (
                "extra args gain a turn, options keep their quoting",
                ("omp", "--model haiku 'a'"),
                ("omp", "--model haiku 'a' 'b'"),
                ("omp", "--model haiku 'b'"),
            ),
            (
                "a turn moves from extra args to the command",
                ("omp", "'a'"),
                ("omp 'a' 'b'", ""),
                ("omp 'b'", ""),
            ),
            (
                "an edit makes an unchanged word positional",
                ("omp --model", "haiku 'x'"),
                ("omp --model sonnet", "haiku 'x'"),
                ("omp --model sonnet", "haiku 'x'"),
            ),
            (
                "a turn repeated after a new one",
                ("omp", "'a'"),
                ("omp", "'a' 'b' 'a'"),
                ("omp", "'b' 'a'"),
            ),
            (
                "a reorder",
                ("omp", "'a'"),
                ("omp", "'b' 'a'"),
                ("omp", "'b' 'a'"),
            ),
            (
                "an unreadable outgoing launch",
                ("omp", "--model $MODEL 'a'"),
                ("omp", "'a' 'b'"),
                ("omp", "'a' 'b'"),
            ),
            (
                "a removed turn",
                ("omp", "'a' 'b'"),
                ("omp", "'a'"),
                ("omp", ""),
            ),
            (
                "a removed leading turn",
                ("omp", "'a' 'b'"),
                ("omp", "'b'"),
                ("omp", "'b'"),
            ),
            (
                "the command gains a turn, extra args unchanged",
                ("omp 'a'", "'x'"),
                ("omp 'a' 'b'", "'x'"),
                ("omp 'b'", ""),
            ),
            (
                "the command gains a leading turn, extra args unchanged",
                ("omp", "'a'"),
                ("omp 'b'", "'a'"),
                ("omp 'b'", ""),
            ),
            (
                "the command repeats a turn the unchanged extra args hold",
                ("omp", "'continue'"),
                ("omp 'continue'", "'continue'"),
                ("omp 'continue'", ""),
            ),
            (
                "a standalone -- in extra args",
                ("omp", "'a'"),
                ("omp", "'a' -- 'b'"),
                ("omp", "-- 'b'"),
            ),
            (
                "a standalone -- in the command",
                ("omp --", "'a'"),
                ("omp --", "'a' 'b'"),
                ("omp", "'a' 'b'"),
            ),
            (
                "a turn added to a command-only launch",
                ("omp 'a'", ""),
                ("omp 'a' 'b'", ""),
                ("omp 'b'", ""),
            ),
            (
                "the command gains a turn before its own --",
                ("omp 'a' -- 'x'", ""),
                ("omp 'a' 'b' -- 'x'", ""),
                ("omp 'b' -- 'x'", ""),
            ),
            (
                "an unreadable outgoing launch strips an unchanged half",
                ("omp 'a'", "$MODEL"),
                ("omp 'a'", "'b'"),
                ("omp", "'b'"),
            ),
        ];
        for (label, outgoing, candidate, (command, extra_args)) in rows {
            let (extra_delivered, command_delivered) = delivered_startup_turns(
                outgoing,
                PreviousLaunch::Declared(&DeclaredOptions::default()),
                candidate,
                &DeclaredOptions::default(),
            );
            let words = shell_words::split(candidate.0).unwrap();
            assert_eq!(
                strip_startup_prompt(
                    candidate.0,
                    "omp",
                    command_delivered.as_deref(),
                    &DeclaredOptions::default()
                )
                .as_deref(),
                Some(command),
                "{label}: command"
            );
            assert_eq!(
                strip_startup_messages(
                    &words,
                    candidate.1,
                    extra_delivered.as_deref(),
                    &DeclaredOptions::default()
                )
                .as_deref(),
                Some(extra_args),
                "{label}: extra args"
            );
        }
    }

    /// A restart that swaps the tool reads the outgoing launch by the outgoing agent's own
    /// options, so a value its table owns is not credited as a delivered turn.
    #[test]
    fn a_tool_swap_reads_the_outgoing_launch_by_its_own_declaration() {
        let swapped = DeclaredOptions {
            switches: vec!["--model".into()],
            value_options: Vec::new(),
        };
        let (extra, _) = delivered_startup_turns(
            ("omp", "--model haiku 'fix it'"),
            PreviousLaunch::Declared(&DeclaredOptions::default()),
            ("myagent", "--model haiku 'fix it' 'more'"),
            &swapped,
        );
        assert_eq!(extra, Some(Vec::new()));
    }

    /// A declared value option owns its next word, so a capture flag shape there is a value,
    /// while the same words with no declaration still refuse.
    #[test]
    fn a_declared_value_option_keeps_a_flag_shaped_value_out_of_capture_flags() {
        let declared = DeclaredOptions {
            switches: Vec::new(),
            value_options: vec!["-t".into()],
        };
        assert!(OmpCliCaptureOptions::parse("-t --no-session hi", &declared).is_ok());
        assert!(
            OmpCliCaptureOptions::parse("-t --no-session hi", &DeclaredOptions::default()).is_err()
        );
        assert!(OmpCliCaptureOptions::parse("-t x --no-session", &declared).is_err());
    }

    /// What a launch delivered is read from its record, so a declaration update between the
    /// launch and the restart does not change it.
    #[test]
    fn a_declaration_update_does_not_reinterpret_the_recorded_launch() {
        let launch = ("omp", "--model haiku 'fix it'");
        let recorded =
            launched_startup_turns(launch.0, launch.1, &DeclaredOptions::default()).unwrap();
        let updated = DeclaredOptions {
            switches: vec!["--model".into()],
            value_options: Vec::new(),
        };
        let candidate = ("omp", "--model haiku 'fix it' 'more'");
        let (from_record, _) = delivered_startup_turns(
            launch,
            PreviousLaunch::Recorded(&recorded),
            candidate,
            &updated,
        );
        let (from_text, _) = delivered_startup_turns(
            launch,
            PreviousLaunch::Declared(&updated),
            candidate,
            &updated,
        );
        assert_eq!(from_record, Some(Vec::new()));
        assert_eq!(from_text, Some(vec!["haiku".into(), "fix it".into()]));
    }
}
