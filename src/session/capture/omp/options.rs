//! Store-affecting OMP CLI flags and shell-syntax screening of `extra_args`.

use super::*;
use crate::session::capture::{
    expansion_cannot_produce_flag, flag_takes_value, inspect_shell_syntax, StartupTurnOptions,
};

/// The `--resume`-style flags: OMP reopens a conversation, or falls back to a picker when the
/// value is omitted.
pub const OMP_RESUME_STYLE_FLAGS: [&str; 4] = ["--resume", "-r", "--session", "--restore"];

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
    pub(crate) fn parse(extra_args: &str, declared: &StartupTurnOptions) -> Result<Self> {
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
                flag_takes_value(arg, argv.get(index + 1).map(String::as_str), declared);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn omp_turns() -> StartupTurnOptions {
        let agent = crate::plugin::bundled_agents::definition("omp").expect("bundled OMP fallback");
        assert!(agent.startup_turns.is_some());
        StartupTurnOptions::from_agent(agent)
    }

    /// A declared value option owns its next word, so a capture flag shape there is a value,
    /// while the same words with no declaration still refuse.
    #[test]
    fn a_declared_value_option_keeps_a_flag_shaped_value_out_of_capture_flags() {
        let declared = StartupTurnOptions {
            value_options: vec!["-t".into()],
            ..StartupTurnOptions::default()
        };
        assert!(OmpCliCaptureOptions::parse("-t --no-session hi", &declared).is_ok());
        assert!(
            OmpCliCaptureOptions::parse("-t --no-session hi", &StartupTurnOptions::default())
                .is_err()
        );
        assert!(OmpCliCaptureOptions::parse("-t x --no-session", &declared).is_err());
    }

    #[test]
    fn bundled_omp_declaration_reads_its_store_flags() {
        let options =
            OmpCliCaptureOptions::parse("--profile p --session-dir /s --cwd /w", &omp_turns())
                .unwrap();
        assert_eq!(options.profile.as_deref(), Some("p"));
        assert_eq!(
            options.session_dir.as_deref(),
            Some(std::path::Path::new("/s"))
        );
        assert_eq!(options.cwd.as_deref(), Some(std::path::Path::new("/w")));
    }
}
