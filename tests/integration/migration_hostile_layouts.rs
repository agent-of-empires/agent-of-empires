//! Migrations from an old schema over app dirs whose files are links, directories or read-only.

use anyhow::Result;
use serial_test::serial;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::common::hermetic_home;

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
///
/// A write-through must leave the outside file byte-identical to the same file
/// after migrating the plain layout.
#[test]
#[serial]
fn migrations_on_hostile_layouts() -> Result<()> {
    let current = agent_of_empires::migrations::current_schema_version();
    let plain = {
        let _home = hermetic_home();
        let app = agent_of_empires::session::get_app_dir()?;
        seed(&app, &agent_of_empires::session::get_profile_dir("work")?)?;
        agent_of_empires::migrations::run_migrations()?;
        snapshot(&app)
            .into_iter()
            .map(|(path, bytes)| (path.strip_prefix(&app).unwrap().to_path_buf(), bytes))
            .collect::<BTreeMap<_, _>>()
    };
    assert!(
        String::from_utf8_lossy(&plain[Path::new("profiles/work/sessions.json")])
            .contains("agent_session_binding"),
        "the plain run did not migrate the session row"
    );
    let plain_text = |rel: &str| String::from_utf8_lossy(&plain[Path::new(rel)]).into_owned();
    assert!(plain_text("config.toml").contains("dracula"));
    assert!(!plain_text("profiles/work/config.toml").contains("theme"));

    type Layout = fn(&Path, &Path, &Path) -> Result<()>;
    type Written = &'static [(&'static str, &'static str)];
    // (layout, setup, error naming the failed migration (None: Ok), marker afterwards,
    // outside file -> plain-run file it must equal)
    let cases: &[(&str, Layout, Option<&str>, Option<u32>, Written)] = &[
        (
            "sessions.json links outside",
            |_, profile, out| move_out(&profile.join("sessions.json"), &out.join("sessions.json")),
            None,
            Some(current),
            &[("sessions.json", "profiles/work/sessions.json")],
        ),
        (
            "config.toml links outside",
            |app, _, out| move_out(&app.join("config.toml"), &out.join("config.toml")),
            None,
            Some(current),
            &[("config.toml", "config.toml")],
        ),
        (
            "profiles links outside",
            |app, _, out| move_out(&app.join("profiles"), &out.join("profiles")),
            None,
            Some(current),
            &[
                ("profiles/work/sessions.json", "profiles/work/sessions.json"),
                ("profiles/work/config.toml", "profiles/work/config.toml"),
            ],
        ),
        (
            ".schema_version links outside",
            |app, _, out| move_out(&app.join(".schema_version"), &out.join("schema_version")),
            None,
            Some(current),
            &[("schema_version", ".schema_version")],
        ),
        (
            // An unreadable marker reads as 0, so v001 runs and stamping it fails.
            ".schema_version is a directory",
            |app, _, _| {
                fs::remove_file(app.join(".schema_version"))?;
                Ok(fs::create_dir(app.join(".schema_version"))?)
            },
            Some("migration v001 (xdg_linux) failed"),
            None,
            &[],
        ),
        (
            // v030 completes and v031 fails to read the sessions file.
            "sessions.json is a directory",
            |_, profile, _| {
                fs::remove_file(profile.join("sessions.json"))?;
                Ok(fs::create_dir(profile.join("sessions.json"))?)
            },
            Some("migration v031 (conversation_provenance) failed"),
            Some(30),
            &[],
        ),
        (
            "sessions.json and config.toml read-only",
            |app, profile, _| {
                for path in [profile.join("sessions.json"), app.join("config.toml")] {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o444))?;
                }
                Ok(())
            },
            None,
            Some(current),
            &[],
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
            None,
            Some(current),
            &[],
        ),
    ];
    for &(name, layout, failed, marker, written) in cases {
        // Root ignores file modes.
        if name.contains("read-only") && nix::unistd::geteuid().is_root() {
            continue;
        }
        let temp = hermetic_home();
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

        match (failed, &result) {
            (None, Ok(())) => {}
            (Some(step), Err(error)) => {
                assert!(format!("{error:#}").contains(step), "{name}: {error:#}")
            }
            _ => panic!("{name}: {result:?}"),
        }
        let found = fs::read_to_string(app.join(".schema_version"))
            .ok()
            .map(|marker| marker.trim().parse::<u32>().unwrap());
        assert_eq!(found, marker, "{name}");
        if written.is_empty() {
            assert_eq!(snapshot(&outside), before, "{name}");
        }
        for (outside_file, plain_file) in written {
            let actual = fs::read(outside.join(outside_file))?;
            assert_eq!(
                String::from_utf8_lossy(&actual),
                String::from_utf8_lossy(&plain[Path::new(plain_file)]),
                "{name}: {outside_file}"
            );
        }
        assert_eq!(symlinks(&app), links, "{name}");
        if let Ok(sessions) = fs::read_to_string(profile.join("sessions.json")) {
            assert!(sessions.contains(ROW), "{name}: {sessions}");
        }
        if failed.is_none() {
            let config = agent_of_empires::session::resolve_config("work")?;
            assert_eq!(config.theme.name, "dracula", "{name}");
        }
    }
    Ok(())
}

/// Every link under `dir` with its target, so a retargeted link shows up.
fn symlinks(dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut links = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_symlink() {
            let target = fs::read_link(&path).unwrap();
            links.push((path, target));
        } else if path.is_dir() {
            links.extend(symlinks(&path));
        }
    }
    links.sort();
    links
}

fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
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
