//! `aoe skill` CLI for discovering and managing agent skills.

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::Value;

use crate::acp::client::discovery::DiscoveryError;
use crate::acp::client::{CodedError, HttpClient, HttpError};
use crate::daemon::transport::path_segment;
use crate::daemon::{ApiErrorCode, DaemonClientError};

use crate::session::skills_model::{
    self, DiscoveredSkill, ReadSkill, SkillError, SkillProvenance, SkillRoot,
};

#[derive(Subcommand, Debug)]
pub enum SkillCommands {
    /// List discovered skills and their source roots.
    List(SkillListArgs),
    /// Print one skill's SKILL.md.
    View(SkillViewArgs),
    /// Create a new AoE-managed skill.
    Add(SkillAddArgs),
    /// Edit an AoE-managed skill.
    Edit(SkillEditArgs),
    /// Copy an external skill into AoE's managed store.
    Adopt(SkillAdoptArgs),
    /// Delete an AoE-managed skill.
    Remove(SkillRemoveArgs),
    /// Copy AoE-managed skills into the agents' own skills directories.
    Sync(SkillSyncArgs),
}

impl SkillCommands {
    /// Writes go through the Daemon. List and view ask a local Daemon that
    /// already runs, else read local files, as they do when it cannot be reached
    /// or is in CityHall mode. With `-p` they always read local files.
    pub fn writes(&self) -> bool {
        !matches!(self, Self::List(_) | Self::View(_))
    }
}

#[derive(Args, Debug)]
pub struct SkillListArgs {
    /// Output machine-readable JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct SkillViewArgs {
    /// Skill directory name.
    directory: String,
    /// Source root id, or aoe-managed.
    #[arg(long, default_value = "aoe-managed")]
    source: String,
    /// Output metadata and content as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct SkillAddArgs {
    /// Skill directory name.
    directory: String,
    /// Short description used in the generated SKILL.md.
    #[arg(long)]
    description: Option<String>,
}

#[derive(Args, Debug)]
pub struct SkillEditArgs {
    /// Managed skill directory name.
    directory: String,
    /// Read replacement SKILL.md from this file. Use - for stdin.
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct SkillAdoptArgs {
    /// External source root id, such as claude-user or agents-standard.
    source: String,
    /// Source skill directory name.
    directory: String,
    /// The folder `aoe skill view --source SOURCE` read the skill from. When given, the skill is
    /// not copied if the source is another folder by now.
    #[arg(long, value_name = "PATH")]
    location: Option<String>,
    /// Destination directory name in AoE's managed store.
    #[arg(long = "as")]
    destination: Option<String>,
}

#[derive(Args, Debug)]
pub struct SkillRemoveArgs {
    /// Managed skill directory name.
    directory: String,
}

#[derive(Args, Debug)]
pub struct SkillSyncArgs {
    /// Limit the sync to these source roots. Repeatable. Defaults to all of them.
    /// With `=LOCATION`, nothing is synced when the root is another folder by now.
    #[arg(long = "root", value_name = "ID[=LOCATION]")]
    roots: Vec<String>,
    /// Take over this skill in the agents' directories, overwriting a skill AoE
    /// does not manage or a propagated copy that was edited there. Repeatable.
    /// Without it a sync never overwrites anything it did not itself write.
    /// Needs `--root ID=LOCATION`, as the sync that reported the conflict prints it.
    #[arg(long = "replace", value_name = "DIRECTORY", requires = "roots")]
    replace: Vec<String>,
    /// Reconcile only this skill. Repeatable. Defaults to every managed skill.
    #[arg(long = "only", value_name = "DIRECTORY")]
    only: Vec<String>,
    /// Output the per-skill outcomes as JSON.
    #[arg(long)]
    json: bool,
}

/// `profile` applies to a list or view that reads local files. A `-p` one
/// (`profile_explicit`) always does, since the Daemon answers for its own profile.
/// For the same reason `adopt` and `sync` refuse a `-p` naming another one.
pub async fn run(profile: &str, profile_explicit: bool, command: SkillCommands) -> Result<()> {
    let local = profile_explicit && !profile.is_empty();
    match command {
        SkillCommands::List(args) => list(profile, local, args).await,
        SkillCommands::View(args) => view(profile, local, args).await,
        SkillCommands::Add(args) => add(args).await,
        SkillCommands::Edit(args) => edit(args).await,
        SkillCommands::Adopt(args) => adopt(local.then_some(profile), args).await,
        SkillCommands::Remove(args) => remove(args).await,
        SkillCommands::Sync(args) => sync(local.then_some(profile), args).await,
    }
}

const LOCAL_NOTE: &str =
    "note: the daemon did not answer this, so AoE read the skills folders directly";

/// The daemon whose answer matches what `adopt` would copy.
fn reader(local: bool) -> Result<Option<HttpClient>> {
    if local {
        return Ok(None);
    }
    match super::mcp::running_local_daemon("this command reads this host's files") {
        Err(error) if error.is::<DiscoveryError>() => {
            tracing::debug!(target: "session.skills", %error, "daemon not asked");
            eprintln!("{LOCAL_NOTE}");
            Ok(None)
        }
        client => client,
    }
}

/// Whether `list` and `view` read local files after this failure to ask the daemon.
/// Any other answer from a daemon stands.
fn reads_local_instead(error: &CodedError) -> bool {
    match error {
        CodedError::Api { code, .. } => *code == Some(ApiErrorCode::CityhallMode),
        CodedError::Http(HttpError::Daemon(error)) => matches!(
            error,
            DaemonClientError::UnixTransport
                | DaemonClientError::Transport
                | DaemonClientError::Timeout
        ),
        CodedError::Http(_) => false,
    }
}

/// The daemon's answer to a read, or `None` to read local files.
async fn ask(client: &HttpClient, path: &str) -> Result<Option<Value>> {
    match client.mutate_coded(Method::GET, path, None).await {
        Ok(reply) => Ok(Some(reply)),
        Err(error) if reads_local_instead(&error) => {
            tracing::debug!(target: "session.skills", error = %error.into_http(), "daemon not asked");
            eprintln!("{LOCAL_NOTE}");
            Ok(None)
        }
        Err(error) => Err(error.into_http().into()),
    }
}

async fn list(profile: &str, local: bool, args: SkillListArgs) -> Result<()> {
    let reply = match reader(local)? {
        Some(client) => ask(&client, "/api/skills").await?,
        None => None,
    };
    let (skills, roots): (Vec<DiscoveredSkill>, Value) = match reply {
        Some(mut reply) => {
            // Typed, so the endpoint's extra fields stay out of `--json`.
            let skills = serde_json::from_value(reply["skills"].take())?;
            (skills, reply["roots"].take())
        }
        None => {
            let mut roots = skills_model::host_skill_roots(profile)?;
            let skills = skills_model::discover(&mut roots, &crate::session::get_app_dir()?);
            (skills, serde_json::to_value(&roots)?)
        }
    };
    let silent = roots.as_array().into_iter().flatten();
    let silent = silent.filter(|root| root["unanswered"] == true);
    if let Some(note) = skills_model::unanswered_note(silent.filter_map(|r| r["label"].as_str())) {
        eprintln!("note: {note}");
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "skills": skills,
                "roots": roots,
            }))?
        );
        return Ok(());
    }
    if skills.is_empty() {
        println!("No skills found.");
        return Ok(());
    }
    println!("{:<24} {:<20} NAME", "DIRECTORY", "SOURCE");
    for skill in skills {
        println!(
            "{:<24} {:<20} {}",
            skill.directory,
            skill.provenance.label(),
            skill.name
        );
    }
    Ok(())
}

async fn view(profile: &str, local: bool, args: SkillViewArgs) -> Result<()> {
    let reply = match reader(local)? {
        Some(client) => {
            let path = format!(
                "/api/skills/{}/{}",
                path_segment(&args.source)?,
                path_segment(&args.directory)?
            );
            ask(&client, &path).await?
        }
        None => None,
    };
    let skill: ReadSkill = match reply {
        Some(reply) => serde_json::from_value(reply)?,
        None => {
            let roots = if args.source == "aoe-managed" {
                Vec::new()
            } else {
                skills_model::host_skill_roots(profile)?
            };
            let provenance = parse_source(&roots, &args.source)?;
            let app_dir = crate::session::get_app_dir()?;
            skills_model::read_skill(&roots, &app_dir, &provenance, &args.directory)
                .map_err(skill_error)?
        }
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&skill)?);
    } else {
        print!("{}", skill.content);
        if let Some(location) = &skill.location {
            let needs = if local {
                format!(" (needs a daemon that serves profile {profile})")
            } else {
                String::new()
            };
            eprintln!(
                "note: to copy this skill into AoE, run: {} adopt {} {} --location {}{needs}",
                skill_command(local.then_some(profile)),
                shell_words::quote(&args.source),
                shell_words::quote(&args.directory),
                shell_words::quote(location)
            );
        }
    }
    Ok(())
}

async fn add(args: SkillAddArgs) -> Result<()> {
    let body = serde_json::json!({
        "directory": args.directory,
        "description": args.description,
    });
    super::daemon_client()
        .await?
        .mutate(Method::POST, "/api/skills", Some(body))
        .await?;
    println!("Created managed skill {}.", args.directory);
    Ok(())
}

async fn edit(args: SkillEditArgs) -> Result<()> {
    let client = super::daemon_client().await?;
    let segment = path_segment(&args.directory)?;
    let content = match args.file {
        Some(path) if path.as_os_str() == "-" => read_stdin_capped()?,
        Some(path) => skills_model::read_file_capped(&path, skills_model::MAX_SKILL_MD_BYTES)
            .with_context(|| format!("failed to read {}", path.display()))?,
        None => {
            let skill = client
                .mutate(
                    Method::GET,
                    &format!("/api/skills/aoe-managed/{segment}"),
                    None,
                )
                .await?;
            let current = skill["content"].as_str().unwrap_or_default();
            edit_with_editor(current)?
        }
    };
    let body = serde_json::json!({ "content": content });
    client
        .mutate(Method::PUT, &format!("/api/skills/{segment}"), Some(body))
        .await?;
    println!(
        "Updated managed skill {}. To update the copies agents have, run: aoe skill sync",
        args.directory
    );
    Ok(())
}

fn edit_with_editor(current: &str) -> Result<String> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("SKILL.md");
    std::fs::write(&path, current)?;
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());
    let mut parts = shell_words::split(&editor).context("failed to parse editor command")?;
    if parts.is_empty() {
        bail!("editor command is empty");
    }
    let program = parts.remove(0);
    let status = Command::new(program)
        .args(parts)
        .arg(&path)
        .status()
        .context("failed to launch editor")?;
    if !status.success() {
        bail!("editor exited with status {status}");
    }
    skills_model::read_file_capped(&path, skills_model::MAX_SKILL_MD_BYTES)
        .context("failed to read edited SKILL.md")
}

fn read_stdin_capped() -> Result<String> {
    let mut buf = Vec::new();
    std::io::stdin()
        .take(skills_model::MAX_SKILL_MD_BYTES + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > skills_model::MAX_SKILL_MD_BYTES {
        bail!(
            "SKILL.md is too large: the limit is {} bytes",
            skills_model::MAX_SKILL_MD_BYTES
        );
    }
    String::from_utf8(buf).context("stdin is not valid UTF-8")
}

async fn adopt(named: Option<&str>, args: SkillAdoptArgs) -> Result<()> {
    let path = format!(
        "/api/skills/{}/{}/adopt",
        path_segment(&args.source)?,
        path_segment(&args.directory)?
    );
    let body = serde_json::json!({
        "destination": args.destination,
        "location": args.location,
        "profile": named,
    });
    let reply = super::daemon_client()
        .await?
        .mutate(Method::POST, &path, Some(body))
        .await?;
    let destination = reply["directory"].as_str().unwrap_or(&args.directory);
    println!(
        "Adopted {} from {} as managed skill {destination}.",
        args.directory,
        reply["location"].as_str().unwrap_or(&args.source)
    );
    Ok(())
}

async fn remove(args: SkillRemoveArgs) -> Result<()> {
    let path = format!("/api/skills/{}", path_segment(&args.directory)?);
    super::daemon_client()
        .await?
        .mutate(Method::DELETE, &path, None)
        .await?;
    println!(
        "Removed managed skill {}. To remove the copies agents have, run: aoe skill sync",
        args.directory
    );
    Ok(())
}

async fn sync(named: Option<&str>, args: SkillSyncArgs) -> Result<()> {
    let (roots, locations) = split_locations(&args.roots);
    if let Some(root) = roots
        .iter()
        .find(|root| !args.replace.is_empty() && !locations.contains_key(*root))
    {
        bail!(
            "Nothing was replaced: --replace needs the folder you checked for {root}. Run \
             `{}`, look at the skill it reports, then run the command it prints.",
            conflict_command(named, &[*root], &args.replace)
        );
    }
    let body = serde_json::json!({
        "roots": roots,
        "replace": args.replace,
        "directories": args.only,
        "locations": locations,
        "profile": named,
    });
    let client = super::daemon_client().await?;
    let reply = match client
        .mutate_coded(Method::POST, "/api/skills/sync", Some(body))
        .await
    {
        Ok(reply) => reply,
        Err(error) => {
            let moved = matches!(
                error,
                CodedError::Api {
                    code: Some(ApiErrorCode::SkillRootMoved),
                    ..
                }
            );
            let error = error.into_http();
            if moved && !args.replace.is_empty() {
                let listed = client.mutate(Method::GET, "/api/skills", None).await;
                let left = still_listed(&roots, &listed.unwrap_or_default());
                if !left.is_empty() {
                    bail!(
                        "{error} To see the conflict again, run: {}",
                        conflict_command(named, &left, &args.replace)
                    );
                }
            }
            return Err(error.into());
        }
    };
    let outcomes: Vec<skills_model::SyncOutcome> =
        serde_json::from_value(reply["outcomes"].clone())?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&outcomes)?);
    } else if outcomes.is_empty() {
        println!("No AoE-managed skills to share.");
    } else {
        println!("{:<24} {:<20} {:<10} DETAIL", "DIRECTORY", "ROOT", "STATUS");
        for outcome in &outcomes {
            println!(
                "{:<24} {:<20} {:<10} {}",
                outcome.directory,
                outcome.root,
                format!("{:?}", outcome.status).to_lowercase(),
                outcome.message.as_deref().unwrap_or("")
            );
        }
        for outcome in &outcomes {
            if outcome.replaceable {
                println!("{}", replace_hint(named, outcome));
            }
        }
    }

    let failed = outcomes
        .iter()
        .filter(|o| o.status == skills_model::SyncStatus::Error)
        .count();
    if failed > 0 {
        bail!("the sync had {failed} error(s), listed above");
    }
    Ok(())
}

/// `aoe skill` with the `-p` this command was given.
fn skill_command(named: Option<&str>) -> String {
    match named {
        Some(profile) => format!("aoe -p {} skill", shell_words::quote(profile)),
        None => "aoe skill".to_string(),
    }
}

/// The ones of `ids` whose folder exists in `listed`, a `GET /api/skills` answer.
fn still_listed<'a>(ids: &[&'a str], listed: &Value) -> Vec<&'a str> {
    let known: Vec<_> = (listed["roots"].as_array().into_iter().flatten())
        .filter(|root| root["exists"] == true)
        .filter_map(|root| root["id"].as_str())
        .collect();
    (ids.iter().copied())
        .filter(|id| known.contains(id))
        .collect()
}

/// The sync that reports a conflict on `skills` in `roots` again, and replaces nothing.
fn conflict_command(named: Option<&str>, roots: &[&str], skills: &[String]) -> String {
    let mut command = format!("{} sync", skill_command(named));
    for root in roots {
        command += &format!(" --root {}", shell_words::quote(root));
    }
    for skill in skills {
        command += &format!(" --only {}", shell_words::quote(skill));
    }
    command
}

fn replace_hint(named: Option<&str>, outcome: &skills_model::SyncOutcome) -> String {
    let skill = shell_words::quote(&outcome.directory);
    format!(
        "To replace {0}, look at {0} in {1} first, then run: {2} sync --root {3} --only {skill} \
         --replace {skill}",
        outcome.directory,
        outcome.location,
        skill_command(named),
        shell_words::quote(&format!("{}={}", outcome.root, outcome.location)),
    )
}

/// Splits each `ID[=LOCATION]` into the ids and the locations by id.
fn split_locations(roots: &[String]) -> (Vec<&str>, HashMap<&str, &str>) {
    let ids = roots
        .iter()
        .map(|root| root.split_once('=').map_or(root.as_str(), |(id, _)| id))
        .collect();
    let locations = roots
        .iter()
        .filter_map(|root| root.split_once('='))
        .collect();
    (ids, locations)
}

fn parse_source(roots: &[SkillRoot], source: &str) -> Result<SkillProvenance> {
    if source == "aoe-managed" {
        return Ok(SkillProvenance::AoeManaged);
    }
    if skills_model::skill_root(roots, source).is_none() {
        let ids = roots
            .iter()
            .map(|root| root.id.as_ref())
            .collect::<Vec<_>>()
            .join(", ");
        bail!("unknown skill source {source:?}; expected one of: {ids}");
    }
    Ok(SkillProvenance::External {
        root: source.to_string(),
    })
}

fn skill_error(error: SkillError) -> anyhow::Error {
    match error {
        SkillError::InvalidInput(message)
        | SkillError::NotFound(message)
        | SkillError::Collision(message)
        | SkillError::Moved(message)
        | SkillError::Unanswered(message) => anyhow::anyhow!("{message}"),
        SkillError::Io(error) => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replace_hint_keeps_the_profile_and_touches_one_skill() {
        let outcome = skills_model::SyncOutcome {
            root: "claude-user".into(),
            location: "/my store/skills".into(),
            directory: "review".into(),
            status: skills_model::SyncStatus::Conflict,
            replaceable: true,
            message: None,
        };
        assert!(replace_hint(Some("work"), &outcome).ends_with(
            "run: aoe -p work skill sync --root 'claude-user=/my store/skills' --only review \
             --replace review"
        ));
    }

    #[test]
    fn the_command_that_shows_a_conflict_again_names_only_roots_that_exist() {
        let listed = serde_json::json!({ "roots": [
            { "id": "claude-user", "exists": true },
            { "id": "gemini-user", "exists": false },
        ] });
        assert!(still_listed(&["opencode-claude", "gemini-user"], &listed).is_empty());
        let left = still_listed(&["opencode-claude", "gemini-user", "claude-user"], &listed);
        let shown = conflict_command(Some("work"), &left, &["my skill".into()]);
        assert_eq!(
            shown,
            "aoe -p work skill sync --root claude-user --only 'my skill'"
        );
    }

    #[test]
    fn only_cityhall_or_an_unreached_daemon_reads_local_files() {
        let api = |status, code| CodedError::Api {
            status,
            code: Some(code),
            text: String::new(),
        };
        let http = |error| CodedError::Http(HttpError::Daemon(error));
        let cityhall = ApiErrorCode::CityhallMode;
        let denied = ApiErrorCode::AccessPolicyDenied;

        for (error, expected) in [
            (api(cityhall.status(), cityhall), true),
            (http(DaemonClientError::UnixTransport), true),
            (http(DaemonClientError::Transport), true),
            (http(DaemonClientError::Timeout), true),
            (api(denied.status(), denied), false),
            (http(DaemonClientError::PeerIdentity), false),
            (CodedError::Http(HttpError::Unauthorized), false),
        ] {
            assert_eq!(reads_local_instead(&error), expected, "{error:?}");
        }
    }
}
