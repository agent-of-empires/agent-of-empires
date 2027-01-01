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

struct FoundItem {
    item_type: String,
    path: PathBuf,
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

    let home_dir = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("Cannot find home directory"))?;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let data_dirs = {
        let mut dirs = vec![home_dir.join(".agent-of-empires")];
        if let Ok(base) = crate::session::xdg_config_base() {
            dirs.push(base.join("agent-of-empires"));
        }
        dirs
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let data_dirs = vec![home_dir.join(".agent-of-empires")];

    let mut found_items: Vec<FoundItem> = Vec::new();

    let running = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .ok();
    let homebrew_prefixes = crate::update::install::homebrew_aoe_prefixes(running.as_deref());
    for prefix in &homebrew_prefixes {
        found_items.push(FoundItem {
            item_type: "homebrew".to_string(),
            path: prefix.clone(),
        });
        println!("Found: Homebrew installation in {}", prefix.display());
    }
    // `brew uninstall` removes these (the Cellar binary and its `bin/aoe` link) itself.
    let brew_owned = |loc: &PathBuf| {
        let target = loc.canonicalize().unwrap_or_else(|_| loc.clone());
        homebrew_prefixes
            .iter()
            .any(|prefix| target.starts_with(prefix.join("Cellar").join("aoe")))
    };

    let mut binary_locations = vec![
        home_dir.join(".local/bin/aoe"),
        PathBuf::from("/usr/local/bin/aoe"),
        home_dir.join("bin/aoe"),
        home_dir.join(".local/bin/agent-of-empires"),
        PathBuf::from("/usr/local/bin/agent-of-empires"),
        home_dir.join("bin/agent-of-empires"),
    ];

    if let Some(canonical) = running {
        if !binary_locations.contains(&canonical) {
            binary_locations.push(canonical);
        }
    }

    for loc in &binary_locations {
        if loc.exists() && !brew_owned(loc) && !found_items.iter().any(|i| i.path == *loc) {
            found_items.push(FoundItem {
                item_type: "binary".to_string(),
                path: loc.clone(),
            });
            println!("Found: Binary at {}", loc.display());
        }
    }

    for data_dir in &data_dirs {
        if data_dir.is_dir() {
            let mut session_count = 0;
            let mut profile_count = 0;
            let profiles_dir = data_dir.join("profiles");
            if profiles_dir.is_dir() {
                if let Ok(entries) = fs::read_dir(&profiles_dir) {
                    for entry in entries.flatten() {
                        if entry.path().is_dir() {
                            profile_count += 1;
                            let sessions_file = entry.path().join("sessions.json");
                            if let Ok(content) = fs::read_to_string(&sessions_file) {
                                session_count += content.matches("\"id\"").count();
                            }
                        }
                    }
                }
            }

            found_items.push(FoundItem {
                item_type: "data".to_string(),
                path: data_dir.clone(),
            });
            println!("Found: Data directory at {}", data_dir.display());
            println!(
                "       {} profiles, {} sessions",
                profile_count, session_count
            );
        }
    }

    let tmux_conf = home_dir.join(".tmux.conf");
    if let Ok(content) = fs::read_to_string(&tmux_conf) {
        if content.contains("# agent-of-empires configuration") {
            found_items.push(FoundItem {
                item_type: "tmux".to_string(),
                path: tmux_conf.clone(),
            });
            println!("Found: tmux configuration in ~/.tmux.conf");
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
        match item.item_type.as_str() {
            "homebrew" => println!("  • Homebrew package: aoe ({})", item.path.display()),
            "binary" => println!("  • Binary: {}", item.path.display()),
            "data" => {
                if args.keep_data {
                    println!("  ○ Data directory: {} (keeping)", item.path.display());
                } else {
                    println!("  • Data directory: {}", item.path.display());
                    println!("    Including: sessions, logs, config");
                }
            }
            "tmux" => {
                if args.keep_tmux_config {
                    println!("  ○ tmux config: ~/.tmux.conf (keeping)");
                } else {
                    println!("  • tmux config block in ~/.tmux.conf");
                }
            }
            _ => {}
        }
    }

    println!();

    if !args.yes && !args.dry_run {
        print!("Proceed with uninstall? [y/N] ");
        io::stdout().flush()?;

        let mut response = String::new();
        io::stdin().read_line(&mut response)?;

        if response.trim().to_lowercase() != "y" {
            println!("Uninstall cancelled.");
            return Ok(());
        }
        println!();
    }

    if args.dry_run {
        println!("Dry run complete. No changes made.");
        return Ok(());
    }

    println!("Uninstalling...");
    println!();

    crate::hooks::uninstall_all_hooks();

    let mut failures: Vec<String> = Vec::new();
    for item in &found_items {
        match item.item_type.as_str() {
            "homebrew" => {
                println!("Removing Homebrew package from {}...", item.path.display());
                let brew = crate::update::install::homebrew_brew(&item.path);
                match crate::update::install::uninstall_via_brew(&brew) {
                    Ok(()) => println!("✓ Homebrew package removed from {}", item.path.display()),
                    Err(error) => {
                        eprintln!("✗ Homebrew package not removed: {error:#}");
                        failures.push(format!("{error:#}"));
                    }
                }
            }
            "binary" => {
                println!("Removing binary at {}...", item.path.display());
                if fs::remove_file(&item.path).is_ok() {
                    println!("✓ Binary removed: {}", item.path.display());
                } else {
                    let removal = Command::new("sudo")
                        .args(["rm", "-f"])
                        .arg(&item.path)
                        .status();
                    let error = match removal {
                        Ok(status) if status.success() => {
                            println!("✓ Binary removed: {}", item.path.display());
                            continue;
                        }
                        Ok(status) => format!("sudo rm exited with {status}"),
                        Err(error) => format!("Could not run sudo: {error}"),
                    };
                    failures.push(format!(
                        "The executable at `{}` could not be removed. Remove it manually \
                         from that location using an administrator account.\n\
                         Removal details: {error}",
                        item.path.display()
                    ));
                }
            }
            "data" if !args.keep_data => {
                println!("Removing data directory...");
                if fs::remove_dir_all(&item.path).is_ok() {
                    println!("✓ Data directory removed: {}", item.path.display());
                }
            }
            "tmux" if !args.keep_tmux_config => {
                println!("Removing tmux configuration...");
                if let Ok(content) = fs::read_to_string(&item.path) {
                    match remove_tmux_config_block(&item.path, &content) {
                        Ok(Some(backup_path)) => {
                            println!("✓ tmux configuration removed (backup: {backup_path})");
                        }
                        Ok(None) => {}
                        Err(error) => failures.push(format!("{error:#}")),
                    }
                }
            }
            _ => {}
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
        let preserved: Vec<_> = found_items
            .iter()
            .filter(|i| i.item_type == "data")
            .collect();
        for item in preserved {
            println!("Note: Data directory preserved at {}", item.path.display());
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
    let start_marker = "# agent-of-empires configuration";
    let end_marker = "# End agent-of-empires configuration";
    let (Some(start), Some(end)) = (content.find(start_marker), content.find(end_marker)) else {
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

    let mut new_content = format!(
        "{}{}",
        &content[..start],
        &content[end + end_marker.len()..]
    );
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
