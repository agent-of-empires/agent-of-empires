//! `agent-of-empires uninstall` command implementation

use anyhow::Result;
use clap::Args;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Args)]
pub struct UninstallArgs {
    /// Keep data directory (sessions, config, logs)
    #[arg(long)]
    keep_data: bool,

    /// Keep tmux configuration
    #[arg(long)]
    keep_tmux_config: bool,

    /// Show what would be removed without removing
    #[arg(long)]
    dry_run: bool,

    /// Skip confirmation prompts
    #[arg(short = 'y')]
    yes: bool,
}

const TMUX_START: &str = "# agent-of-empires configuration";
const TMUX_END: &str = "# End agent-of-empires configuration";

#[derive(Debug, PartialEq, Eq)]
enum FoundItem {
    Homebrew(PathBuf),
    Binary(PathBuf),
    Data {
        path: PathBuf,
        profiles: usize,
        sessions: usize,
    },
    Tmux(PathBuf),
}

impl FoundItem {
    fn keep(&self, args: &UninstallArgs) -> bool {
        match self {
            Self::Data { .. } => args.keep_data,
            Self::Tmux(_) => args.keep_tmux_config,
            _ => false,
        }
    }
}

/// Read-only discovery. Host paths and the Homebrew probe results are resolved by `run`.
fn discover_items(
    home: &Path,
    system_bin_dir: &Path,
    xdg_config_base: Option<&Path>,
    running: Option<PathBuf>,
    homebrew_prefixes: &[PathBuf],
) -> Vec<FoundItem> {
    let mut items: Vec<_> = homebrew_prefixes
        .iter()
        .cloned()
        .map(FoundItem::Homebrew)
        .collect();
    // `brew uninstall` removes the Cellar binary and its `bin/aoe` link itself.
    let brew_owned = |loc: &Path| {
        let target = loc.canonicalize();
        let target = target.as_deref().unwrap_or(loc);
        homebrew_prefixes
            .iter()
            .any(|prefix| target.starts_with(prefix.join("Cellar").join("aoe")))
    };
    let mut binary_locations = vec![
        home.join(".local/bin/aoe"),
        system_bin_dir.join("aoe"),
        home.join("bin/aoe"),
        home.join(".local/bin/agent-of-empires"),
        system_bin_dir.join("agent-of-empires"),
        home.join("bin/agent-of-empires"),
    ];
    if let Some(running) = running {
        if !binary_locations.contains(&running) {
            binary_locations.push(running);
        }
    }
    for path in binary_locations {
        if path.exists()
            && !brew_owned(&path)
            && !items.iter().any(|item| {
                matches!(item, FoundItem::Homebrew(found) | FoundItem::Binary(found) if found == &path)
            })
        {
            items.push(FoundItem::Binary(path));
        }
    }

    let data_dirs = std::iter::once(home.join(".agent-of-empires"))
        .chain(xdg_config_base.map(|base| base.join("agent-of-empires")));
    for path in data_dirs.filter(|path| path.is_dir()) {
        let (mut profiles, mut sessions) = (0, 0);
        if let Ok(entries) = fs::read_dir(path.join("profiles")) {
            for entry in entries.flatten() {
                let profile = entry.path();
                if profile.is_dir() {
                    profiles += 1;
                    if let Ok(content) = fs::read_to_string(profile.join("sessions.json")) {
                        sessions += content.matches("\"id\"").count();
                    }
                }
            }
        }
        items.push(FoundItem::Data {
            path,
            profiles,
            sessions,
        });
    }

    let tmux_conf = home.join(".tmux.conf");
    if fs::read_to_string(&tmux_conf).is_ok_and(|content| content.contains(TMUX_START)) {
        items.push(FoundItem::Tmux(tmux_conf));
    }
    items
}

fn confirm_and_remove(
    args: &UninstallArgs,
    prompt: impl FnOnce() -> io::Result<String>,
    cleanup: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if args.dry_run {
        println!("Dry run complete. No changes made.");
        return Ok(());
    }
    if !args.yes {
        if !prompt()?.trim().eq_ignore_ascii_case("y") {
            println!("Uninstall cancelled.");
            return Ok(());
        }
        println!();
    }
    cleanup()
}

fn remove_binary_file(path: &Path) -> bool {
    println!("Removing binary at {}...", path.display());
    if fs::remove_file(path).is_ok() {
        println!("✓ Binary removed: {}", path.display());
        true
    } else {
        false
    }
}

fn remove_data_directory(path: &Path) {
    println!("Removing data directory...");
    if fs::remove_dir_all(path).is_ok() {
        println!("✓ Data directory removed: {}", path.display());
    }
}

fn remove_tmux_configuration(path: &Path) -> Result<()> {
    println!("Removing tmux configuration...");
    if let Ok(content) = fs::read_to_string(path) {
        if let Some(backup_path) = remove_tmux_config_block(path, &content)? {
            println!("✓ tmux configuration removed (backup: {backup_path})");
        }
    }
    Ok(())
}

#[tracing::instrument(target = "cli.session", skip_all)]
pub async fn run(args: UninstallArgs) -> Result<()> {
    println!("╔════════════════════════════════════════╗");
    println!("║     Agent of Empires Uninstaller       ║");
    println!("╚════════════════════════════════════════╝");
    println!();

    if args.dry_run {
        println!("DRY RUN MODE - Nothing will be removed");
        println!();
    }

    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("Cannot find home directory"))?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let xdg_config_base = crate::session::xdg_config_base().ok();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let xdg_config_base: Option<PathBuf> = None;

    let running = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .ok();
    let homebrew_prefixes = crate::update::install::homebrew_aoe_prefixes(running.as_deref());
    let found_items = discover_items(
        &home,
        Path::new("/usr/local/bin"),
        xdg_config_base.as_deref(),
        running,
        &homebrew_prefixes,
    );
    for item in &found_items {
        match item {
            FoundItem::Homebrew(prefix) => {
                println!("Found: Homebrew installation in {}", prefix.display());
            }
            FoundItem::Binary(path) => println!("Found: Binary at {}", path.display()),
            FoundItem::Data {
                path,
                profiles,
                sessions,
            } => {
                println!("Found: Data directory at {}", path.display());
                println!("       {profiles} profiles, {sessions} sessions");
            }
            FoundItem::Tmux(_) => println!("Found: tmux configuration in ~/.tmux.conf"),
        }
    }

    println!();

    if found_items.is_empty() {
        println!("Agent of Empires does not appear to be installed.");
        return Ok(());
    }

    println!("The following will be removed:");
    println!();

    for item in &found_items {
        match item {
            FoundItem::Homebrew(prefix) => {
                println!("  • Homebrew package: aoe ({})", prefix.display());
            }
            FoundItem::Binary(path) => println!("  • Binary: {}", path.display()),
            FoundItem::Data { path, .. } => {
                if item.keep(&args) {
                    println!("  ○ Data directory: {} (keeping)", path.display());
                } else {
                    println!("  • Data directory: {}", path.display());
                    println!("    Including: sessions, logs, config");
                }
            }
            FoundItem::Tmux(_) => {
                if item.keep(&args) {
                    println!("  ○ tmux config: ~/.tmux.conf (keeping)");
                } else {
                    println!("  • tmux config block in ~/.tmux.conf");
                }
            }
        }
    }

    println!();

    let prompt = || {
        print!("Proceed with uninstall? [y/N] ");
        io::stdout().flush()?;
        let mut response = String::new();
        io::stdin().read_line(&mut response)?;
        Ok(response)
    };
    confirm_and_remove(&args, prompt, || remove_installation(&args, &found_items))
}

fn remove_installation(args: &UninstallArgs, found_items: &[FoundItem]) -> Result<()> {
    println!("Uninstalling...");
    println!();

    crate::hooks::uninstall_all_hooks();

    let mut failures: Vec<String> = Vec::new();
    for item in found_items.iter().filter(|item| !item.keep(args)) {
        match item {
            FoundItem::Homebrew(prefix) => {
                println!("Removing Homebrew package from {}...", prefix.display());
                let brew = crate::update::install::homebrew_brew(prefix);
                match crate::update::install::uninstall_via_brew(&brew) {
                    Ok(()) => println!("✓ Homebrew package removed from {}", prefix.display()),
                    Err(error) => {
                        eprintln!("✗ Homebrew package not removed: {error:#}");
                        failures.push(format!("{error:#}"));
                    }
                }
            }
            FoundItem::Binary(path) => {
                if !remove_binary_file(path) {
                    let removal = Command::new("sudo").args(["rm", "-f"]).arg(path).status();
                    let error = match removal {
                        Ok(status) if status.success() => {
                            println!("✓ Binary removed: {}", path.display());
                            continue;
                        }
                        Ok(status) => format!("sudo rm exited with {status}"),
                        Err(error) => format!("Could not run sudo: {error}"),
                    };
                    failures.push(format!(
                        "The executable at `{}` could not be removed. Remove it manually \
                         from that location using an administrator account.\n\
                         Removal details: {error}",
                        path.display()
                    ));
                }
            }
            FoundItem::Data { path, .. } => remove_data_directory(path),
            FoundItem::Tmux(path) => {
                if let Err(error) = remove_tmux_configuration(path) {
                    failures.push(format!("{error:#}"));
                }
            }
        }
    }

    if !failures.is_empty() {
        println!();
        anyhow::bail!("Uninstall incomplete: {}", failures.join("; "));
    }

    println!();
    println!("╔════════════════════════════════════════╗");
    println!("║     Uninstall complete!                ║");
    println!("╚════════════════════════════════════════╝");
    println!();

    if args.keep_data {
        for item in found_items {
            if let FoundItem::Data { path, .. } = item {
                println!("Note: Data directory preserved at {}", path.display());
            }
        }
    }

    if args.keep_tmux_config {
        println!("Note: tmux config preserved in ~/.tmux.conf");
    }

    println!();
    println!("Thank you for using Agent of Empires!");
    println!("Feedback: https://github.com/agent-of-empires/agent-of-empires/issues");

    Ok(())
}

fn remove_tmux_config_block(path: &Path, content: &str) -> Result<Option<String>> {
    let (Some(start), Some(end)) = (content.find(TMUX_START), content.find(TMUX_END)) else {
        return Ok(None);
    };

    let backup_path = format!("{}.bak.aoe-uninstall", path.display());
    if let Err(error) = fs::write(&backup_path, content) {
        anyhow::bail!(
            "The tmux configuration was left unchanged. To finish manually, copy `~/.tmux.conf` \
             to a writable backup location, then remove the Agent of Empires configuration block.\n\
             Backup details: {backup_path}: {error}"
        );
    }

    let mut new_content = format!("{}{}", &content[..start], &content[end + TMUX_END.len()..]);
    while new_content.contains("\n\n\n") {
        new_content = new_content.replace("\n\n\n", "\n\n");
    }
    new_content.truncate(new_content.trim_end().len());
    new_content.push('\n');
    if let Err(error) = fs::write(path, new_content) {
        anyhow::bail!(
            "The tmux configuration could not be updated. The original is saved at `{backup_path}`. \
             To finish manually, make a copy of that backup, remove the Agent of Empires \
             configuration block from the copy, and use it to replace `~/.tmux.conf`.\n\
             Rewrite details: {}: {error}",
            path.display()
        );
    }
    Ok(Some(backup_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fixture(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn discovery_excludes_brew_owned_binaries_using_supplied_prefixes() {
        let home = tempfile::tempdir().unwrap();
        let prefix_root = tempfile::tempdir().unwrap();
        let prefix = prefix_root.path().canonicalize().unwrap();
        let system = prefix.join("bin");
        let cellar_binary = prefix.join("Cellar/aoe/1.0/bin/aoe");
        let brew_link = system.join("aoe");
        let legacy_binary = system.join("agent-of-empires");
        let local_binary = home.path().join(".local/bin/aoe");
        for path in [&cellar_binary, &legacy_binary, &local_binary] {
            write_fixture(path, "inert binary fixture");
        }
        std::os::unix::fs::symlink(&cellar_binary, &brew_link).unwrap();
        let tmux = home.path().join(".tmux.conf");
        write_fixture(&tmux, "set -g mouse on\n");

        let items = discover_items(
            home.path(),
            &system,
            None,
            Some(cellar_binary.clone()),
            std::slice::from_ref(&prefix),
        );
        assert_eq!(
            items,
            [
                FoundItem::Homebrew(prefix),
                FoundItem::Binary(local_binary),
                FoundItem::Binary(legacy_binary),
            ]
        );
        assert_eq!(fs::read_link(brew_link).unwrap(), cellar_binary);
        assert_eq!(fs::read_to_string(tmux).unwrap(), "set -g mouse on\n");
    }

    #[test]
    fn uninstall_preserves_fixture_until_confirmed() -> Result<()> {
        let config = format!("{TMUX_START}\n{TMUX_END}\n");
        for (input, yes, dry_run, remove) in [
            ("n\n", false, false, false),
            ("", false, false, false),
            ("yes\n", false, false, false),
            ("", true, true, false),
            (" Y\n", false, false, true),
            ("", true, false, true),
        ] {
            let args = UninstallArgs {
                keep_data: false,
                keep_tmux_config: false,
                dry_run,
                yes,
            };
            let home = tempfile::tempdir()?;
            let binary = home.path().join("bin/aoe");
            let hook = home.path().join("hooks/status");
            let tmux = home.path().join(".tmux.conf");
            let backup = home.path().join(".tmux.conf.bak.aoe-uninstall");
            let files = [(&binary, "fixture"), (&hook, "idle"), (&tmux, &config[..])];
            for (path, contents) in files {
                write_fixture(path, contents);
            }
            let prompt = || {
                assert!(!yes, "unexpected prompt");
                Ok(input.to_owned())
            };
            let mut called = false;
            confirm_and_remove(&args, prompt, || {
                called = true;
                fs::remove_file(&hook)?;
                assert!(remove_binary_file(&binary));
                remove_tmux_configuration(&tmux)?;
                Ok(())
            })?;
            assert_eq!(called, remove, "{input:?}, yes={yes}, dry_run={dry_run}");
            if remove {
                assert!(!binary.exists() && !hook.exists());
                assert_eq!(fs::read_to_string(&backup)?, config);
                assert_eq!(fs::read_to_string(&tmux)?, "\n");
            } else {
                for (path, contents) in files {
                    assert_eq!(fs::read_to_string(path)?, contents);
                }
                assert!(!backup.exists());
            }
        }
        Ok(())
    }

    #[test]
    fn discovers_and_removes_only_selected_fixture_files() {
        let home = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let binary = home.path().join(".local/bin/aoe");
        let running = system.path().join("other-location/current-exe");
        let legacy_data = home.path().join(".agent-of-empires");
        let legacy_config = legacy_data.join("config.toml");
        let xdg_data = config.path().join("agent-of-empires");
        let sessions = xdg_data.join("profiles/main/sessions.json");
        let tmux = home.path().join(".tmux.conf");
        let backup = home.path().join(".tmux.conf.bak.aoe-uninstall");
        let unrelated = config.path().join("keep.txt");
        let tmux_content = "set -g mouse on\n# agent-of-empires configuration\nset -g status off\n# End agent-of-empires configuration\nset -g history-limit 1000\n";
        let files = [
            (&binary, "inert binary fixture"),
            (&running, "inert running binary fixture"),
            (&legacy_config, "default_profile = \"main\"\n"),
            (&sessions, r#"[{"id":"first"},{"id":"second"}]"#),
            (&tmux, tmux_content),
            (&unrelated, "unrelated fixture"),
        ];
        for (path, contents) in files {
            write_fixture(path, contents);
        }
        let running = running.canonicalize().unwrap();
        let items = discover_items(
            home.path(),
            system.path(),
            Some(config.path()),
            Some(running.clone()),
            &[],
        );
        assert_eq!(
            items,
            [
                FoundItem::Binary(binary.clone()),
                FoundItem::Binary(running.clone()),
                FoundItem::Data {
                    path: legacy_data.clone(),
                    profiles: 0,
                    sessions: 0,
                },
                FoundItem::Data {
                    path: xdg_data.clone(),
                    profiles: 1,
                    sessions: 2,
                },
                FoundItem::Tmux(tmux.clone()),
            ]
        );
        for (path, contents) in files {
            assert_eq!(fs::read_to_string(path).unwrap(), contents);
        }
        assert!(!backup.exists());

        let mut args = UninstallArgs {
            keep_data: true,
            keep_tmux_config: true,
            dry_run: false,
            yes: true,
        };
        let mut selected = items.iter().filter(|item| !item.keep(&args));
        for expected in [&binary, &running] {
            let Some(FoundItem::Binary(path)) = selected.next() else {
                panic!("expected a fixture binary");
            };
            assert_eq!(path, expected);
            assert!(remove_binary_file(path));
            assert!(!path.exists());
        }
        assert_eq!(selected.count(), 0);
        for (path, contents) in &files[2..] {
            assert_eq!(fs::read_to_string(path).unwrap(), *contents);
        }
        assert!(!backup.exists());

        args.keep_data = false;
        args.keep_tmux_config = false;
        for item in items[2..].iter().filter(|item| !item.keep(&args)) {
            match item {
                FoundItem::Data { path, .. } => remove_data_directory(path),
                FoundItem::Tmux(path) => remove_tmux_configuration(path).unwrap(),
                _ => panic!("expected fixture data or tmux config"),
            }
        }
        assert!(!legacy_data.exists());
        assert!(!xdg_data.exists());
        assert_eq!(fs::read_to_string(backup).unwrap(), tmux_content);
        assert_eq!(
            fs::read_to_string(tmux).unwrap(),
            "set -g mouse on\n\nset -g history-limit 1000\n"
        );
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "unrelated fixture");
    }

    #[test]
    fn uninstall_keeps_tmux_config_when_backup_cannot_be_written() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".tmux.conf");
        let original = "set -g mouse on\n# agent-of-empires configuration\n\
                        set -g status off\n# End agent-of-empires configuration\n";
        fs::write(&path, original).unwrap();
        fs::create_dir(tmp.path().join(".tmux.conf.bak.aoe-uninstall")).unwrap();

        let error = remove_tmux_config_block(&path, original).unwrap_err();

        let message = error.to_string();
        let (guidance, detail) = message.split_once("\nBackup details: ").unwrap();
        assert!(guidance.contains("left unchanged"));
        assert!(guidance.contains("writable backup location"));
        assert!(guidance.contains("remove the Agent of Empires configuration block"));
        assert!(detail.contains(".tmux.conf.bak.aoe-uninstall"));
        assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
    }

    #[test]
    fn uninstall_keeps_backup_when_tmux_config_cannot_be_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".tmux.conf");
        let backup = tmp.path().join(".tmux.conf.bak.aoe-uninstall");
        let original = "# agent-of-empires configuration\nset -g mouse on\n\
                        # End agent-of-empires configuration\n";
        // A directory forces the rewrite to fail even when the test runs as root.
        fs::create_dir(&path).unwrap();

        let error = remove_tmux_config_block(&path, original).unwrap_err();

        let message = error.to_string();
        let (guidance, detail) = message.split_once("\nRewrite details: ").unwrap();
        assert!(guidance.contains(&backup.display().to_string()));
        assert!(guidance.contains("use it to replace `~/.tmux.conf`"));
        assert!(detail.contains(&path.display().to_string()));
        assert_eq!(fs::read(backup).unwrap(), original.as_bytes());
    }
}
