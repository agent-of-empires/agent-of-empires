//! Migrations from an old schema over app dirs whose files are links, directories or read-only.

use anyhow::Result;
use serial_test::serial;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

use crate::common::setup_temp_home;

const ROW: &str = "2929292929292929";

fn seed(app: &Path, profile: &Path) -> Result<()> {
    fs::write(app.join(".schema_version"), "29")?;
    fs::write(app.join("config.toml"), "default_profile = 'work'\n")?;
    fs::write(profile.join("config.toml"), "[theme]\nname = 'dracula'\n")?;
    fs::write(
        profile.join("sessions.json"),
        format!(
            r#"[{{"id":"{ROW}","agent_session_id":"legacy","retroactive_capture_excludes":["excluded"]}}]"#
        ),
    )?;
    Ok(())
}

fn move_out(path: &Path, outside: &Path) -> Result<()> {
    fs::rename(path, outside)?;
    symlink(outside, path)?;
    Ok(())
}

/// Expected outcome of `run_migrations` from schema 29 over each layout. Links to
/// files are followed and written through, as `Storage` does; a directory where a
/// file belongs fails at the migration that first reads or writes it.
#[test]
#[serial]
fn migrations_on_hostile_layouts() -> Result<()> {
    let current = agent_of_empires::migrations::current_schema_version();
    type Layout = fn(&Path, &Path, &Path) -> Result<()>;
    // (layout, setup, Ok, marker afterwards, outside files rewritten)
    let cases: &[(&str, Layout, bool, Option<u32>, bool)] = &[
        (
            "sessions.json links outside",
            |_, profile, out| move_out(&profile.join("sessions.json"), &out.join("sessions.json")),
            true,
            Some(current),
            true,
        ),
        (
            "config.toml links outside",
            |app, _, out| move_out(&app.join("config.toml"), &out.join("config.toml")),
            true,
            Some(current),
            true,
        ),
        (
            "profiles links outside",
            |app, _, out| move_out(&app.join("profiles"), &out.join("profiles")),
            true,
            Some(current),
            true,
        ),
        (
            ".schema_version links outside",
            |app, _, out| move_out(&app.join(".schema_version"), &out.join("schema_version")),
            true,
            Some(current),
            true,
        ),
        (
            // An unreadable marker reads as 0, so v001 runs and stamping it fails.
            ".schema_version is a directory",
            |app, _, _| {
                fs::remove_file(app.join(".schema_version"))?;
                Ok(fs::create_dir(app.join(".schema_version"))?)
            },
            false,
            None,
            false,
        ),
        (
            // v030 completes and v031 fails to read the sessions file.
            "sessions.json is a directory",
            |_, profile, _| {
                fs::remove_file(profile.join("sessions.json"))?;
                Ok(fs::create_dir(profile.join("sessions.json"))?)
            },
            false,
            Some(30),
            false,
        ),
        (
            "sessions.json and config.toml read-only",
            |app, profile, _| {
                for path in [profile.join("sessions.json"), app.join("config.toml")] {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o444))?;
                }
                Ok(())
            },
            true,
            Some(current),
            false,
        ),
        (
            "sessions.json dangles",
            |_, profile, out| {
                fs::remove_file(profile.join("sessions.json"))?;
                Ok(symlink(
                    out.join("missing.json"),
                    profile.join("sessions.json"),
                )?)
            },
            true,
            Some(current),
            false,
        ),
    ];
    for &(name, layout, ok, marker, rewritten) in cases {
        // Root ignores file modes.
        if name.contains("read-only") && nix::unistd::geteuid().is_root() {
            continue;
        }
        let temp = setup_temp_home();
        let app = agent_of_empires::session::get_app_dir()?;
        let profile = agent_of_empires::session::get_profile_dir("work")?;
        let outside = temp.path().join("outside");
        fs::create_dir(&outside)?;
        seed(&app, &profile)?;
        layout(&app, &profile, &outside)?;
        let links = symlinks(&app);
        let before = snapshot(&outside);

        let result = std::panic::catch_unwind(agent_of_empires::migrations::run_migrations)
            .unwrap_or_else(|_| panic!("{name}: migrations panicked"));

        assert_eq!(result.is_ok(), ok, "{name}: {result:?}");
        let found = fs::read_to_string(app.join(".schema_version"))
            .ok()
            .map(|marker| marker.trim().parse::<u32>().unwrap());
        assert_eq!(found, marker, "{name}");
        assert_eq!(snapshot(&outside) != before, rewritten, "{name}");
        assert_eq!(symlinks(&app), links, "{name}");
        if let Ok(sessions) = fs::read_to_string(profile.join("sessions.json")) {
            assert!(sessions.contains(ROW), "{name}: {sessions}");
        }
        if ok {
            let config = agent_of_empires::session::resolve_config("work")?;
            assert_eq!(config.theme.name, "dracula", "{name}");
        }
    }
    Ok(())
}

fn symlinks(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut links = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_symlink() {
            links.push(path);
        } else if path.is_dir() {
            links.extend(symlinks(&path));
        }
    }
    links.sort();
    links
}

fn snapshot(dir: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else if let Ok(bytes) = fs::read(&path) {
            files.push((path, bytes));
        }
    }
    files.sort();
    files
}
