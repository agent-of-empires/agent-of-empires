//! `aoe project` subcommands: manage the project registry used by the

use anyhow::{bail, Context, Result};
use clap::{ArgGroup, Args, Subcommand, ValueEnum, ValueHint};
use reqwest::Method;
use std::path::PathBuf;

use crate::daemon::transport::path_segment;
use crate::session::{Project, ProjectScope};

#[derive(Subcommand)]
pub enum ProjectCommands {
    /// List registered projects
    #[command(alias = "ls")]
    List(ProjectListArgs),

    /// Add a project to the registry
    Add(ProjectAddArgs),

    /// Change a registered project's default tool
    Edit(ProjectEditArgs),

    /// Remove a project from the registry
    #[command(alias = "rm")]
    Remove(ProjectRemoveArgs),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum ScopeFilter {
    All,
    Global,
    Profile,
}

#[derive(Args)]
pub struct ProjectListArgs {
    /// Output as JSON
    #[arg(long)]
    pub(crate) json: bool,

    /// Filter by scope (default: all)
    #[arg(long, value_enum, default_value = "all")]
    pub(crate) scope: ScopeFilter,
}

impl ProjectListArgs {
    pub(crate) fn json(&self) -> bool {
        self.json
    }

    pub(crate) fn scope(&self) -> ScopeFilter {
        self.scope
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum ScopeArg {
    Global,
    Profile,
}

#[derive(Args)]
pub struct ProjectAddArgs {
    /// Path to the project directory: a git repository, or any directory to run sessions in place
    #[arg(value_hint = ValueHint::DirPath)]
    path: PathBuf,

    /// Display name (defaults to the directory's basename)
    #[arg(long)]
    name: Option<String>,

    /// Registry scope. When omitted: defaults to GLOBAL, unless `-p <profile>`
    /// was passed at the top level, in which case it defaults to PROFILE
    /// (scoping the entry to that profile only).
    #[arg(long, value_enum)]
    scope: Option<ScopeArg>,

    /// Allow the same canonical path in the global and selected profile scopes.
    /// The profile entry shadows the global entry in merged views.
    #[arg(long)]
    allow_override: bool,

    /// Default base branch for new worktree branches created against this
    /// project, whether it is the launch repo or an extra repo in a multi-repo
    /// workspace. An explicit session base wins; when omitted, falls back to
    /// the global/profile `worktree.default_base_branch`, then the repo's
    /// detected default branch.
    #[arg(long = "base-branch")]
    base_branch: Option<String>,

    /// Agent that new sessions at this project's exact path start with when
    /// `aoe add` gets no `--tool`, `--cmd` or `--fork-from`, in place of the profile's default tool
    #[arg(long, value_parser = non_blank_tool)]
    default_tool: Option<String>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("default_tool_change").required(true)))]
pub struct ProjectEditArgs {
    /// Project name or path to edit. A name wins over a relative path; pass
    /// `./<dir>` or an absolute path to select by path
    #[arg(value_hint = ValueHint::AnyPath)]
    name_or_path: String,

    /// Registry scope the project is in. When omitted: defaults to GLOBAL,
    /// unless `-p <profile>` was passed at the top level, in which case it
    /// defaults to PROFILE.
    #[arg(long, value_enum)]
    scope: Option<ScopeArg>,

    /// Agent that new sessions at this project's exact path start with when
    /// `aoe add` gets no `--tool`, `--cmd` or `--fork-from`, in place of the profile's default tool
    #[arg(long, value_parser = non_blank_tool, group = "default_tool_change")]
    default_tool: Option<String>,

    /// Remove the project's default tool, so the profile's default tool applies
    #[arg(long, group = "default_tool_change")]
    clear_default_tool: bool,
}

#[derive(Args)]
pub struct ProjectRemoveArgs {
    /// Project name or path to remove
    #[arg(value_hint = ValueHint::AnyPath)]
    name_or_path: String,

    /// Registry scope to remove from. When omitted: defaults to GLOBAL,
    /// unless `-p <profile>` was passed at the top level, in which case it
    /// defaults to PROFILE.
    #[arg(long, value_enum)]
    scope: Option<ScopeArg>,
}

#[tracing::instrument(target = "cli.project", skip_all, fields(profile = %profile, profile_explicit))]
pub async fn run(profile: &str, profile_explicit: bool, command: ProjectCommands) -> Result<()> {
    match command {
        ProjectCommands::List(_) => bail!("internal error: runtime read reached local dispatch"),
        ProjectCommands::Add(args) => add(profile, profile_explicit, args).await,
        ProjectCommands::Edit(args) => edit(profile, profile_explicit, args).await,
        ProjectCommands::Remove(args) => remove(profile, profile_explicit, args).await,
    }
}

fn non_blank_tool(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("the tool name cannot be blank".to_string());
    }
    Ok(value.to_string())
}

fn resolve_default_scope(profile_explicit: bool) -> ProjectScope {
    if profile_explicit {
        ProjectScope::Profile
    } else {
        ProjectScope::Global
    }
}

fn scope_or_default(arg: Option<ScopeArg>, profile_explicit: bool) -> ProjectScope {
    match arg {
        Some(ScopeArg::Global) => ProjectScope::Global,
        Some(ScopeArg::Profile) => ProjectScope::Profile,
        None => resolve_default_scope(profile_explicit),
    }
}

/// The profile a write targets: the one named with `-p`, else the Daemon's
/// default, since the Daemon's store is the authority.
async fn target_profile(profile: &str, profile_explicit: bool) -> Result<String> {
    if profile_explicit && !profile.is_empty() {
        return Ok(profile.to_string());
    }
    let profiles = super::daemon_client()
        .await?
        .mutate(Method::GET, "/api/profiles", None)
        .await?;
    profiles
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["is_default"] == true)
        .and_then(|p| p["name"].as_str())
        .map(str::to_string)
        .context("the Daemon reported no default profile")
}

async fn add(profile: &str, profile_explicit: bool, args: ProjectAddArgs) -> Result<()> {
    let scope = scope_or_default(args.scope, profile_explicit);
    // The Daemon resolves a path in its own working directory, so it is
    // anchored here, where the user typed it. Whether it exists is the
    // Daemon's call.
    let path = std::path::absolute(&args.path)?;
    let profile = if scope == ProjectScope::Profile || profile_explicit {
        target_profile(profile, profile_explicit).await?
    } else {
        String::new()
    };
    let body = serde_json::json!({
        "profile": profile,
        "scope": scope.as_str(),
        "path": path.to_string_lossy(),
        "name": args.name,
        "allow_override": args.allow_override,
        "default_base_branch": args.base_branch,
        "overrides": { "default_tool": args.default_tool },
    });
    let value = super::runtime_write(Method::POST, "/api/projects", Some(body)).await?;
    let saved: crate::daemon::ProjectResponse = serde_json::from_value(value)?;
    println!(
        "✓ Registered project '{}' [{}] at {}",
        saved.name,
        scope.as_str(),
        saved.path
    );
    if let Some(base) = &saved.default_base_branch {
        println!("  Default base branch: {base}");
    }
    if let Some(tool) = &saved.overrides.default_tool {
        println!("  Default tool: {}", super::terminal_text(tool));
    }
    // Only checkable where the path exists on this machine.
    let local = std::path::Path::new(&saved.path);
    if local.is_dir() && !Project::new(saved.name, &saved.path, scope).is_git() {
        println!(
            "  Note: not a git repository; sessions open directly in this folder \
             (no worktree per session, branches, or diff view)."
        );
    }
    Ok(())
}

fn project_path(name_or_path: &str, scope: ProjectScope, profile: Option<&str>) -> Result<String> {
    // A bare argument stays a candidate name, and a `./` or `../` one is sent
    // as a path. Both are anchored here, not in the Daemon's cwd.
    let anchored = std::path::absolute(name_or_path)?;
    let anchored = anchored.to_string_lossy();
    let explicit_path = matches!(
        std::path::Path::new(name_or_path).components().next(),
        Some(std::path::Component::CurDir | std::path::Component::ParentDir)
    );
    let segment = if explicit_path {
        path_segment(&anchored)
    } else {
        path_segment(name_or_path).or_else(|_| path_segment(&anchored))
    }?;
    let mut path = format!(
        "/api/projects/{segment}?scope={}&path={}",
        scope.as_str(),
        percent_encoding::utf8_percent_encode(&anchored, percent_encoding::NON_ALPHANUMERIC)
    );
    if let Some(profile) = profile {
        path.push_str(&format!(
            "&profile={}",
            percent_encoding::utf8_percent_encode(profile, percent_encoding::NON_ALPHANUMERIC)
        ));
    }
    Ok(path)
}

async fn edit(profile: &str, profile_explicit: bool, args: ProjectEditArgs) -> Result<()> {
    let scope = scope_or_default(args.scope, profile_explicit);
    let profile = if scope == ProjectScope::Profile || profile_explicit {
        Some(target_profile(profile, profile_explicit).await?)
    } else {
        None
    };
    let path = project_path(&args.name_or_path, scope, profile.as_deref())?;
    let body = serde_json::json!({ "overrides": { "default_tool": args.default_tool } });
    let value = super::runtime_write(Method::PATCH, &path, Some(body)).await?;
    let saved: crate::daemon::ProjectResponse = serde_json::from_value(value)?;
    match &saved.overrides.default_tool {
        Some(tool) => println!(
            "✓ Default tool: {} for project '{}' [{}]",
            super::terminal_text(tool),
            super::terminal_text(&saved.name),
            scope.as_str()
        ),
        None => println!(
            "✓ Cleared the default tool of project '{}' [{}]",
            super::terminal_text(&saved.name),
            scope.as_str()
        ),
    }
    Ok(())
}

async fn remove(profile: &str, profile_explicit: bool, args: ProjectRemoveArgs) -> Result<()> {
    let scope = scope_or_default(args.scope, profile_explicit);
    let profile = if scope == ProjectScope::Profile {
        Some(target_profile(profile, profile_explicit).await?)
    } else {
        None
    };
    let path = project_path(&args.name_or_path, scope, profile.as_deref())?;
    let value = super::runtime_write(Method::DELETE, &path, None).await?;
    let removed: crate::daemon::ProjectResponse = serde_json::from_value(value)?;
    println!(
        "✓ Removed project '{}' [{}] (was at {})",
        removed.name,
        scope.as_str(),
        removed.path
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;
    use clap::Parser;

    #[test]
    fn a_dot_relative_argument_selects_by_path_and_a_bare_one_stays_a_name() {
        let encode = |value: &str| {
            crate::daemon::transport::path_segment(value)
                .unwrap()
                .to_string()
        };
        for (argument, segment) in [
            ("foo", encode("foo")),
            ("foo/bar", encode("foo/bar")),
            (
                "./foo",
                encode(&std::path::absolute("./foo").unwrap().to_string_lossy()),
            ),
            (
                "../foo",
                encode(&std::path::absolute("../foo").unwrap().to_string_lossy()),
            ),
            (
                ".",
                encode(&std::path::absolute(".").unwrap().to_string_lossy()),
            ),
        ] {
            let path =
                super::project_path(argument, crate::session::ProjectScope::Global, None).unwrap();
            assert!(
                path.starts_with(&format!("/api/projects/{segment}?")),
                "{argument}: {path}"
            );
        }
    }

    #[test]
    fn default_tool_arguments_are_validated_at_parse_time() {
        let cases: &[(&[&str], Option<ErrorKind>)] = &[
            (
                &["aoe", "project", "edit", "foo", "--default-tool", "claude"],
                None,
            ),
            (
                &["aoe", "project", "edit", "foo", "--clear-default-tool"],
                None,
            ),
            (
                &[
                    "aoe",
                    "project",
                    "add",
                    "/tmp/x",
                    "--default-tool",
                    "claude",
                ],
                None,
            ),
            (
                &[
                    "aoe",
                    "project",
                    "edit",
                    "foo",
                    "--default-tool",
                    "claude",
                    "--clear-default-tool",
                ],
                Some(ErrorKind::ArgumentConflict),
            ),
            (
                &["aoe", "project", "edit", "foo"],
                Some(ErrorKind::MissingRequiredArgument),
            ),
            (
                &["aoe", "project", "edit", "foo", "--default-tool", ""],
                Some(ErrorKind::ValueValidation),
            ),
            (
                &["aoe", "project", "edit", "foo", "--default-tool", "   "],
                Some(ErrorKind::ValueValidation),
            ),
            (
                &["aoe", "project", "add", "/tmp/x", "--default-tool", ""],
                Some(ErrorKind::ValueValidation),
            ),
            (
                &["aoe", "project", "add", "/tmp/x", "--default-tool", "  "],
                Some(ErrorKind::ValueValidation),
            ),
        ];
        for (argv, expected) in cases {
            let outcome = crate::cli::Cli::try_parse_from(*argv).map(|_| ());
            match (outcome, expected) {
                (Ok(()), None) => {}
                (Err(err), Some(kind)) => assert_eq!(err.kind(), *kind, "{argv:?}: {err}"),
                (Ok(()), Some(kind)) => panic!("{argv:?}: parsed, expected {kind:?}"),
                (Err(err), None) => panic!("{argv:?}: expected to parse, got {err}"),
            }
        }
    }
}
