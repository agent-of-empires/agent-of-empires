//! Server-run `npm install -g` for a session's ACP adapter (#2109).

use serde::Serialize;

use crate::acp::adapters::AdapterRef;
use crate::acp::agent_registry::AgentSpec;
use crate::acp::supervisor::{apply_agent_command_override, command_override_for_spawn};
use crate::server::api::sessions::cityhall_block_non_structured;
use crate::server::api::{api_error, find_instance};

use super::*;

/// Serializes `install-agent`'s `npm install -g` into one global prefix. Each step has
/// a timeout, so a stalled registry cannot hold the lock.
static INSTALL_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Per-stream cap on npm output echoed back; lifecycle scripts can be verbose.
const MAX_INSTALL_LOG_BYTES: usize = 64 * 1024;

const INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// `timeout` inside the container ends the switch to a staged adapter, which killing the
/// runtime's client would not.
const PUBLISH_LIMIT: [&str; 2] = ["timeout", "30"];
/// The exit status when time ran out, from coreutils and from BusyBox.
const PUBLISH_TIMED_OUT: [i32; 2] = [124, 143];
/// Longer than [`PUBLISH_LIMIT`], so the plugin grant lock outlasts the switch.
const PUBLISH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);
const PUBLISH_LATE: &str =
    "The sandbox took more than 30s to switch to the new connector. Try again.";

fn truncate_install_log(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    if text.len() <= MAX_INSTALL_LOG_BYTES {
        return text.into_owned();
    }
    let mut cut = MAX_INSTALL_LOG_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n... [truncated, output exceeded {MAX_INSTALL_LOG_BYTES} bytes]",
        &text[..cut]
    )
}

/// On `success` the client respawns the session itself via `/acp/spawn`.
#[derive(Serialize)]
pub struct InstallAgentResponse {
    pub session_id: String,
    pub package: String,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// Other sessions parked on the same adapter that were queued to respawn.
    pub recovered_sessions: usize,
}

fn install_timed_out(message: &str) -> Response {
    api_error(StatusCode::GATEWAY_TIMEOUT, "install_timeout", message)
}

/// Run a bounded install command; `kill_on_drop` reaps it on timeout.
async fn run_install(
    mut command: tokio::process::Command,
    limit: std::time::Duration,
    stdin: Option<&[u8]>,
    start_error: (&str, String),
    timeout_message: &str,
) -> Result<std::process::Output, Response> {
    use tokio::io::AsyncWriteExt;
    let run = async {
        let Some(input) = stdin else {
            return command.kill_on_drop(true).output().await;
        };
        let mut child = command
            .kill_on_drop(true)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let mut pipe = child.stdin.take();
        let feed = async move {
            if let Some(pipe) = pipe.as_mut() {
                // A command that exits early closes the pipe; its status and stderr say why.
                _ = pipe.write_all(input).await;
                _ = pipe.shutdown().await;
            }
        };
        tokio::join!(feed, child.wait_with_output()).1
    };
    match tokio::time::timeout(limit, run).await {
        Ok(Ok(o)) => Ok(o),
        Ok(Err(e)) => Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            start_error.0,
            format!("{}: {e}", start_error.1),
        )),
        Err(_) => Err(install_timed_out(timeout_message)),
    }
}

async fn install_on_host(package: &str) -> Result<std::process::Output, Response> {
    let Ok(npm) = which::which("npm") else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "npm_missing",
            "`npm` is not on the daemon's PATH. Start `aoe serve` from a shell where `which npm` resolves.",
        ));
    };
    let mut command = tokio::process::Command::new(&npm);
    command.arg("install").arg("-g").arg(package);
    run_install(
        command,
        INSTALL_TIMEOUT,
        None,
        (
            "npm_start_failed",
            "npm install failed to start".to_string(),
        ),
        "`npm install -g` did not finish within 180s.",
    )
    .await
}

/// Whether the session's sandbox container is running.
pub(super) async fn container_running(session_id: &str) -> bool {
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        crate::containers::DockerContainer::from_session_id(&sid)
            .is_running()
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

/// Sets `p` to the prefix whose `bin` PATH finds first for `$1`, or for `$4`, the image's copy,
/// before a plugin's first install. npm's own prefix stands unless that copy shadows it (the sandbox image links its adapters in /usr/local/bin) or it is
/// off PATH (the dev image's nvm): then the `bin` dir of that copy, else of `npm`, takes the install.
/// PATH entries are first made absolute, without a repeated or trailing slash or a `.` step. Shells
/// disagree on how `command -v` spells a relative one, and a later `cd` would read it from another
/// directory. Directory identity handles aliases without changing PATH order. `..` can follow a link.
/// The `:` appended to `f` keeps a last empty entry, which field splitting would drop.
macro_rules! container_prefix {
    () => {
        concat!(
            r#"f=$PATH:; IFS=:; set -f; q=; for e in $f; do case $e in /*) ;; ""|.) e=$PWD;; "#,
            r#"*) e=$PWD/${e#./};; esac; while :; do case $e in *//*) e=${e%%//*}/${e#*//};; "#,
            r#"*/./*) e=${e%%/./*}/${e#*/./};; */.) e=${e%.};; ?*/) e=${e%/};; *) break;; esac; done; "#,
            r#"q=$q${q:+:}$e; done; unset IFS; set +f; PATH=$q; "#,
            r#"path_reaches() { f=$PATH:; IFS=:; set -f; for e in $f; do "#,
            r#"if [ "$e" = "$1" ] || [ "$e" -ef "$1" ]; then unset IFS; set +f; return 0; fi; "#,
            r#"if [ "$#" -gt 1 ] && { [ "$e" = "$2" ] || [ "$e" -ef "$2" ]; }; then break; fi; "#,
            r#"done; unset IFS; set +f; return 1; }; "#,
            r#"b=$(command -v "$1" || command -v "$4"); d=${b%/*}; p=$(npm prefix -g); "#,
            r#"if ! path_reaches "$p/bin" "$d"; then "#,
            r#"[ "$b" ] || { b=$(command -v npm); d=${b%/*}; }; "#,
            r#"case $d in ?*/bin) p=${d%/bin};; esac; fi; "#,
        )
    };
}

/// `sh -c <this> sh <binary> <package>`. `--force` lets npm replace a link it did not make, and
/// `--globalconfig` keeps the image's registry and proxy settings, which npm looks up under the
/// prefix. It fails when PATH does not find the new copy. With the prefix off PATH, a version
/// manager's shim counts as the new one: asdf and nodenv write a script, mise and Volta link each
/// command to the program that `npm` links to.
const CONTAINER_INSTALL_SCRIPT: &str = concat!(
    container_prefix!(),
    r#"npm install -g --force --globalconfig "$(npm config get globalconfig)" "#,
    r#"--prefix "$p" "$2" || exit; hash -r; a=$(command -v "$1"); "#,
    r#"[ "$a" -ef "$p/bin/$1" ] && exit; if ! path_reaches "$p/bin"; then "#,
    r#"[ "$a" ] && { [ "$a" -ef "$(command -v npm)" ] "#,
    r#"|| grep -qE '(asdf|nodenv)"? exec ' "$a"; } && exit; fi; "#,
    r#"echo "npm installed $1 in $p/bin, but the Session's PATH finds ${a:-none} instead. "#,
    r#"Put $p/bin first on the PATH in the sandbox environment, or remove any other copy." >&2; exit 1"#,
);

/// Builds a plugin's adapter in a directory of its own, which nothing runs yet:
/// `sh -c <this> sh <binary> <plugin>/<agent> <bin path> <image binary> <sha256 of stdin> <version dir> <package@version>`,
/// with `package.json` on the first line of stdin and `package-lock.json` after it. The hash stops a
/// command run by hand from installing files that changed since the approval it was made under.
const CONTAINER_STAGE_SCRIPT: &str = concat!(
    container_prefix!(),
    r#"path_reaches "$p/bin" || { echo "$p/bin is not on PATH" >&2; exit 1; }; "#,
    r#"set -e; t="$p/lib/aoe-plugin-adapters/$2"; n="$t/$6"; mkdir -p "$t"; mkdir "$n"; cd "$n"; "#,
    r#"IFS= read -r m; printf '%s\n' "$m" > package.json; cat > package-lock.json; "#,
    r#"[ "$(cat package.json package-lock.json | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-64)" = "$5" ] "#,
    r#"|| { echo "The plugin's files changed since AoE made this command. Copy it again." >&2; false; } "#,
    r#"&& npm ci --ignore-scripts --no-audit --no-fund "#,
    r#"&& node -e 'const fs = require("node:fs"), path = require("node:path"); "#,
    r#"const [spec, binary, selected] = process.argv.slice(1), at = spec.lastIndexOf("@"); "#,
    r#"const name = spec.slice(0, at), version = spec.slice(at + 1); "#,
    r#"const root = fs.realpathSync.native(path.join("node_modules", name)); "#,
    r#"const manifest = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8")); "#,
    r#"const refuse = () => { throw new Error("The installed package does not match the approved connector."); }; "#,
    r#"if (manifest.name !== name || manifest.version !== version) refuse(); "#,
    r#"const bin = manifest.bin, rel = typeof bin === "string" "#,
    r#"? (name.split("/").pop() === binary ? bin : undefined) "#,
    r#": bin && typeof bin === "object" && !Array.isArray(bin) ? bin[binary] : undefined; "#,
    r#"if (typeof rel !== "string") refuse(); "#,
    r#"const target = fs.realpathSync.native(path.isAbsolute(rel) ? rel : root + path.sep + rel); "#,
    r#"if (!target.startsWith(root + path.sep) || !fs.statSync(target).isFile() "#,
    r#"|| target !== fs.realpathSync.native(selected)) refuse();' -- "$7" "$4" "$3" "#,
    r#"&& chmod +x "$3" "#,
    r#"|| { cd /; rm -rf "$n"; exit 1; }"#,
);

/// After rechecking approval, atomically point the PATH link at `.aoe-entry` in the staged version
/// root. Launch pins that version before following `.aoe-entry` to the npm bin.
/// Reclaim the previous version and old stages unless a connector still runs from them.
const CONTAINER_PUBLISH_SCRIPT: &str = concat!(
    container_prefix!(),
    r#"set -e; t="$p/lib/aoe-plugin-adapters/$2"; l="$p/bin/.$1.$6"; [ -x "$t/$6/$3" ]; "#,
    r#"mkdir -p "$p/bin"; ln -s "$t/$6/$3" "$t/$6/.aoe-entry"; o=$(readlink "$p/bin/$1" || :); "#,
    r#"ln -s "$t/$6/.aoe-entry" "$l"; mv -f "$l" "$p/bin/$1"; hash -r; "#,
    r#"[ "$(command -v "$1")" -ef "$t/$6/$3" ] || "#,
    r#"{ echo "PATH does not run the new $1 in $p/bin." >&2; exit 1; }; "#,
    r#"drop() { for r in "$1"/.run.*; do "#,
    r#"if [ -e "$r" ] && kill -0 "${r##*.}" 2>/dev/null; then return; fi; done; rm -rf "$1" || :; }; "#,
    r#"case $o in "$t"/*) o=${o#"$t"/}; drop "$t/${o%%/*}";; esac; "#,
    r#"find "$t" -mindepth 1 -maxdepth 1 ! -name "$6" -mmin +60 | while IFS= read -r d; do drop "$d"; done"#,
);

/// Removes a staged version unless PATH was switched to it, with the same arguments.
const CONTAINER_DISCARD_SCRIPT: &str = concat!(
    container_prefix!(),
    r#"n="$p/lib/aoe-plugin-adapters/$2/$6"; "#,
    r#"[ "$(readlink "$p/bin/$1")" = "$n/.aoe-entry" ] || rm -rf "$n""#,
);

/// The npm install of a session's adapter.
#[derive(Debug)]
struct NpmInstall {
    /// What PATH finds it as in a container; a plugin's adapter has a name of its own.
    binary: String,
    package: String,
    /// A plugin's adapter, which installs in a container from its approved lock.
    plugin: Option<PluginLock>,
}

#[derive(Debug)]
struct PluginLock {
    /// `<plugin>/<agent>`, so two agents never share an install.
    key: String,
    /// The package's bin beneath the install.
    bin: String,
    /// The binary's plain name, which the image's copy has.
    image_binary: String,
    /// Where the Daemon reads the two files, for the command to run by hand.
    dir: std::path::PathBuf,
    stdin: Vec<u8>,
}

impl NpmInstall {
    /// `Ok(None)` when npm can't install `binary`. A plugin's adapter is refused when its lock
    /// isn't the approved one or can't work without install scripts, in words for a person.
    fn of(binary: &str, owner: Option<&AdapterRef>) -> Result<Option<Self>, String> {
        let Some(AdapterRef::Plugin(adapter)) = owner else {
            return Ok(
                crate::acp::install_hints::npm_package_for(binary).map(|package| Self {
                    binary: binary.to_string(),
                    package,
                    plugin: None,
                }),
            );
        };
        let Some(digest) = &adapter.granted_digest else {
            let id = &adapter.plugin_id;
            return Err(format!(
                "Plugin `{id}`'s connector files are missing or can't be read. Run `aoe plugin update {id}` where the Daemon runs. If that doesn't help, ask the plugin's author for a fixed version."
            ));
        };
        let (inputs, bin) = adapter.sandbox_inputs(digest).map_err(|error| {
            tracing::warn!(target: "acp.adapters", plugin = %adapter.plugin_id, agent = %adapter.agent_id, %error, "sandbox adapter install refused");
            adapter.sandbox_refusal(&error)
        })?;
        // JSON has no newline inside a string, so the manifest fits on the first line.
        let mut stdin = inputs.package_json;
        stdin.retain(|byte| *byte != b'\n');
        stdin.push(b'\n');
        stdin.extend(inputs.package_lock);
        Ok(Some(Self {
            binary: adapter.container_binary(),
            package: format!("{}@{}", adapter.upstream_package, adapter.upstream_pin),
            plugin: Some(PluginLock {
                key: format!("{}/{}", adapter.plugin_id, adapter.agent_id),
                bin,
                image_binary: adapter.binary.clone(),
                dir: adapter.plugin_dir.join(&adapter.package_dir),
                stdin,
            }),
        }))
    }

    /// The commands to run inside the container. A plugin's adapter is staged, then published or
    /// discarded, and `version` names its new directory.
    fn steps(&self, version: &str) -> Vec<Vec<String>> {
        let step = |script: &str, args: &[&str]| {
            ["sh", "-c", script, "sh", &self.binary]
                .iter()
                .chain(args)
                .map(|arg| arg.to_string())
                .collect()
        };
        match &self.plugin {
            Some(lock) => {
                let hash = crate::acp::adapters::sha256_hex(&lock.stdin);
                let args: [&str; 6] = [
                    &lock.key,
                    &lock.bin,
                    &lock.image_binary,
                    &hash,
                    version,
                    &self.package,
                ];
                [
                    CONTAINER_STAGE_SCRIPT,
                    CONTAINER_PUBLISH_SCRIPT,
                    CONTAINER_DISCARD_SCRIPT,
                ]
                .map(|script| step(script, &args))
                .into()
            }
            None => vec![step(CONTAINER_INSTALL_SCRIPT, &[&self.package])],
        }
    }

    /// The same install as a shell command to run by hand where the Daemon runs.
    fn by_hand(&self, session_id: &str, options: &[String]) -> String {
        let Some(lock) = &self.plugin else {
            return shell_words::join(exec_argv(session_id, options, false, &self.steps("")[0]));
        };
        let file = |name| shell_words::quote(&lock.dir.join(name).to_string_lossy()).into_owned();
        // Each run needs a version dir of its own, so the shell names it.
        let steps = self.steps("");
        let exec = |step: &[String], stdin| {
            let argv = exec_argv(session_id, options, stdin, &step[..step.len() - 2]);
            format!(
                r#"{} "$v" {}"#,
                shell_words::join(argv),
                shell_words::quote(&self.package),
            )
        };
        format!(
            r"v=$(date +%s)-$$; {{ tr -d '\n' < {}; echo; cat {}; }} | {} && {}",
            file("package.json"),
            file("package-lock.json"),
            exec(&steps[0], true),
            exec(&steps[1], false),
        )
    }
}

/// The `exec` options that give a command the launch's directory, from which a relative PATH entry
/// resolves, and the PATH the sandbox environment sets, when it sets one.
async fn launch_options(instance: &crate::session::Instance) -> Vec<String> {
    use crate::session::environment::{collect_environment, resolved_sandbox_config};
    let mut instance = instance.clone();
    tokio::task::spawn_blocking(move || {
        // As a restart does, so the live container's directory outranks a stale pin.
        instance.adopt_live_container_workdir();
        let workdir = instance.container_workdir();
        let Some(sandbox) = instance.sandbox_info.as_ref() else {
            return Vec::new();
        };
        let config = resolved_sandbox_config(&instance.source_profile, instance.repo_config_path());
        let path = collect_environment(&config, sandbox)
            .iter()
            .find(|entry| entry.key() == "PATH")
            .map(|entry| format!("PATH={}", entry.value()));
        ["-w".to_string(), workdir]
            .into_iter()
            .chain(path.into_iter().flat_map(|path| ["-e".to_string(), path]))
            .collect()
    })
    .await
    .expect("reading the launch options panicked")
}

/// `<runtime> exec` of `command` in the session's container, with the launch's `options`.
fn exec_argv(session_id: &str, options: &[String], stdin: bool, command: &[String]) -> Vec<String> {
    [crate::containers::runtime_binary(), "exec"]
        .into_iter()
        .chain(stdin.then_some("-i"))
        .map(str::to_string)
        .chain(options.iter().cloned())
        .chain([crate::containers::DockerContainer::generate_name(
            session_id,
        )])
        .chain(command.iter().cloned())
        .collect()
}

/// Whether a restart would still run the adapter in `resolved`, from the same launch `options`.
async fn launch_unchanged(
    state: &AppState,
    session_id: &str,
    options: &[String],
    resolved: &(String, Option<AdapterRef>),
) -> bool {
    let instances = state.instances.read().await;
    let instance = instances.iter().find(|row| row.id == session_id).cloned();
    drop(instances);
    let Some(instance) = instance else {
        return false;
    };
    launch_options(&instance).await == options
        && matches!(session_adapter(state, &instance).await.target, Ok(current) if current == *resolved)
}

/// Install inside the session's running sandbox container via `<runtime> exec`.
async fn install_in_container(
    state: &AppState,
    session_id: &str,
    options: &[String],
    install: &NpmInstall,
    resolved: &(String, Option<AdapterRef>),
) -> Result<std::process::Output, Response> {
    if !container_running(session_id).await {
        return Err(refusal(InstallBlock::ContainerNotRunning, None));
    }
    let exec = |step: &[String], stdin: Option<&[u8]>, limit, late: &'static str| {
        let argv = exec_argv(session_id, options, stdin.is_some(), step);
        let mut command = tokio::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        let failed = format!("`{} exec` failed to start", argv[0]);
        let stdin = stdin.map(<[u8]>::to_vec);
        async move {
            run_install(
                command,
                limit,
                stdin.as_deref(),
                ("exec_start_failed", failed),
                late,
            )
            .await
        }
    };
    let steps = install.steps(&uuid::Uuid::new_v4().simple().to_string());
    let stdin = install.plugin.as_ref().map(|lock| lock.stdin.as_slice());
    let staged = exec(
        &steps[0],
        stdin,
        INSTALL_TIMEOUT,
        "npm did not finish the install in the sandbox within 180s.",
    )
    .await?;
    if !staged.status.success() {
        return Ok(staged);
    }
    let changed = || {
        api_error(
            StatusCode::CONFLICT,
            "adapter_changed",
            "AoE could not confirm that a restart would run this connector, because the Session's settings or the plugin's approval may have changed during the install. Try again.",
        )
    };
    let ([_, publish, discard], Some(AdapterRef::Plugin(adapter))) =
        (steps.as_slice(), &resolved.1)
    else {
        if !launch_unchanged(state, session_id, options, resolved).await {
            return Err(changed());
        }
        return Ok(staged);
    };
    let discard = || async {
        if let Err(error) = exec(discard, None, PUBLISH_TIMEOUT, PUBLISH_LATE).await {
            tracing::warn!(target: "acp.adapters", session = %session_id, status = %error.status(), "staged sandbox adapter left behind");
        }
    };
    // Held through the switch, so an update or a revoked approval can't land in between.
    let adapter = adapter.clone();
    let approval = tokio::task::spawn_blocking(move || {
        let held = adapter.hold_approval();
        // Another process may have toggled a plugin since this one last read them.
        crate::plugin::reload_registry();
        held
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|held| held.map_err(|error| error.to_string()));
    // Under the grant lock, so another plugin can't take the Session over before the switch.
    let approval = match approval {
        Ok(grant) if launch_unchanged(state, session_id, options, resolved).await => Ok(grant),
        Ok(_) => Err("the Session launches something else now".to_string()),
        Err(error) => Err(error),
    };
    let approval = match approval {
        Ok(grant) => grant,
        Err(error) => {
            tracing::warn!(target: "acp.adapters", session = %session_id, %error, "sandbox adapter install not published");
            discard().await;
            return Err(changed());
        }
    };
    let limited: Vec<String> = PUBLISH_LIMIT
        .iter()
        .map(|arg| arg.to_string())
        .chain(publish.iter().cloned())
        .collect();
    let switch = exec(&limited, None, PUBLISH_TIMEOUT, PUBLISH_LATE);
    // A task of its own, so a dropped request can't release the approval mid-switch.
    let published = tokio::spawn(async move {
        let _approval = approval;
        switch.await
    })
    .await
    .map_err(|error| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "exec_start_failed",
            format!("The switch to the new connector failed: {error}"),
        )
    })??;
    if published
        .status
        .code()
        .is_some_and(|code| PUBLISH_TIMED_OUT.contains(&code))
    {
        return Err(install_timed_out(PUBLISH_LATE));
    }
    // npm's output is the first step's.
    if published.status.success() {
        // Settings aren't under the grant lock, so they can change while the switch runs.
        if !launch_unchanged(state, session_id, options, resolved).await {
            return Err(changed());
        }
        return Ok(staged);
    }
    // Without an exit code the switch may still run.
    if published.status.code().is_some() {
        discard().await;
    }
    Ok(published)
}

const UNKNOWN_REPAIR_TARGET: &str = "AoE cannot confirm which connector failed. Start the agent again before installing its connector.";

struct SessionAdapter {
    agent: String,
    target: Result<(String, Option<AdapterRef>), SupervisorError>,
    current_missing_connector: bool,
}

/// The agent a session's Structured view spawns as, and its adapter binary and owner.
async fn session_adapter(state: &AppState, instance: &crate::session::Instance) -> SessionAdapter {
    let agent = pick_agent(state, instance, instance.agent_name.as_deref()).await;
    let adapter = state
        .acp_supervisor
        .resolve_agent(
            &agent,
            &instance.source_profile,
            instance.repo_config_path(),
        )
        .await;
    // Failure ownership is valid only for the current admitted row.
    let command_override = command_override_for_spawn(&instance.tool, &instance.command);
    let failed = state
        .acp_supervisor
        .failed_adapter(
            &instance.id,
            &agent,
            &instance.source_profile,
            instance.repo_config_path(),
            command_override.as_ref(),
        )
        .await;
    let known_failure = failed.is_some()
        || state
            .acp_supervisor
            .has_current_proxy_failure(
                &instance.id,
                &agent,
                &instance.source_profile,
                instance.repo_config_path(),
                command_override.as_ref(),
            )
            .await;
    let missing_connector = failed
        .as_ref()
        .is_some_and(|failed| failed.missing_connector);
    let failed = failed.map(|failed| (failed.spec, failed.fallback_baseline));
    let adapter = adapter.and_then(|spec| install_adapter(instance, &agent, spec, failed));
    let adapter = adapter.map(|spec| {
        let owner = spec.adapter_ref();
        (spec.command, owner)
    });
    let adapter = if known_failure {
        adapter
    } else if let Ok(resolved) = adapter {
        let store = Arc::clone(&state.acp_event_store);
        let id = instance.id.clone();
        tokio::task::spawn_blocking(move || {
            let unresolved = store
                .unassigned_compatibility_failure(&id)
                .unwrap_or_else(|error| {
                    tracing::warn!(target: "acp.supervisor", session = %id, %error,
                    "could not identify connector repair target from event log");
                    true
                });
            if unresolved {
                // A current invalid plugin lock takes priority over an old failure.
                NpmInstall::of(&resolved.0, resolved.1.as_ref())
                    .map_err(SupervisorError::AgentUnavailable)?;
                Err(SupervisorError::AgentUnavailable(
                    UNKNOWN_REPAIR_TARGET.into(),
                ))
            } else {
                Ok(resolved)
            }
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(target: "acp.supervisor", session = %instance.id, %error,
                "could not check connector repair target");
            Err(SupervisorError::AgentUnavailable(
                UNKNOWN_REPAIR_TARGET.into(),
            ))
        })
    } else {
        adapter
    };
    SessionAdapter {
        agent,
        current_missing_connector: missing_connector && adapter.is_ok(),
        target: adapter,
    }
}

/// Validate today's launch baselines before selecting a retained failed target.
fn install_adapter(
    instance: &crate::session::Instance,
    agent: &str,
    current: AgentSpec,
    failed: Option<(AgentSpec, Option<AgentSpec>)>,
) -> Result<AgentSpec, SupervisorError> {
    launched_adapter(instance, agent, &current)?;
    if let Some((failed, fallback_baseline)) = failed {
        if let Some(baseline) = fallback_baseline {
            launched_adapter(instance, agent, &baseline)?;
        }
        Ok(failed)
    } else {
        Ok(current)
    }
}

/// The binary and owner of `spec` as the Session's restart launches it. A command override that
/// starts something else is refused: installing the row's package would not change what runs.
fn launched_adapter(
    instance: &crate::session::Instance,
    agent: &str,
    spec: &AgentSpec,
) -> Result<(), SupervisorError> {
    let Some(ovr) = command_override_for_spawn(&instance.tool, &instance.command) else {
        return Ok(());
    };
    let mut overridden = spec.clone();
    apply_agent_command_override(agent, true, &ovr, &mut overridden)?;
    if overridden.command != spec.command {
        return Err(SupervisorError::AgentUnavailable(format!(
            "This Session's command override starts `{}`, which AoE does not install. Update the program it starts yourself.",
            overridden.command
        )));
    }
    Ok(())
}

/// How to install a session's adapter, for the startup error banner. Describes
/// the adapter `install-agent` installs, which for a custom `agent_acp_cmd`
/// agent is none.
#[derive(Serialize)]
pub struct AgentInstallInfo {
    pub agent: String,
    pub display_name: String,
    pub install_command: Option<String>,
    pub npm_installable: bool,
    /// Why aoe won't install the adapter, such as a plugin's unapproved lock or a command
    /// override, and what to do about it.
    pub install_refused: Option<String>,
    /// The latest launch found this connector missing and it is still the repair target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_missing_connector: Option<bool>,
    /// Whether `install-agent` accepts requests for this Session.
    pub install_allowed: bool,
    /// Why it doesn't, when it doesn't.
    pub install_blocked: Option<InstallBlock>,
    pub sandboxed: bool,
    /// The in-container install for a sandboxed session's npm adapter, run where the Daemon runs.
    pub container_install_command: Option<String>,
    /// How aoe supplies this Session's pinned adapter (`managed`, `auto_install_off` or
    /// `prebuilt`), whatever this dashboard may do; `None` for any other adapter.
    pub managed_by: Option<InstallBlock>,
    /// How to install aoe's copy of a pinned adapter while automatic installs are off.
    pub doctor_command: Option<String>,
}

/// `GET /api/sessions/{id}/acp/install-info`
pub async fn agent_install_info(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    let SessionAdapter {
        agent,
        target,
        current_missing_connector,
    } = session_adapter(&state, &instance).await;
    // A host Session runs only aoe's own copy of a pinned adapter, never a global one.
    let (binary, owner, unavailable) = match target {
        Ok((binary, owner)) => (Some(binary), owner, None),
        Err(SupervisorError::AgentUnavailable(reason)) => (None, None, Some(reason)),
        Err(_) => (None, None, None),
    };
    // core's hint would install core's copy over a plugin's adapter.
    let hint = binary
        .as_deref()
        .filter(|_| match &owner {
            None => true,
            Some(AdapterRef::Core(_)) => instance.is_sandboxed(),
            Some(AdapterRef::Plugin(_)) => false,
        })
        .and_then(crate::acp::install_hints::install_hint_for)
        .map(str::to_string);
    let install = binary
        .as_deref()
        .filter(|_| owner.is_none() || instance.is_sandboxed())
        .map_or(Ok(None), |binary| NpmInstall::of(binary, owner.as_ref()));
    let (install, install_refused) = match install {
        Ok(install) => (install, unavailable),
        Err(reason) => (None, Some(reason)),
    };
    let npm_installable = install.is_some();
    let container_install_command = match install.filter(|_| instance.is_sandboxed()) {
        Some(install) => Some(install.by_hand(&id, &launch_options(&instance).await)),
        None => None,
    };
    let pinned = owner.filter(|_| !instance.is_sandboxed());
    let managed = pinned.is_some();
    let managed_by = pinned.as_ref().map(managed_block);
    // A stopped container outranks the install setting: the screen offers to
    // start it even when installs are off. Only dashboards that can't respawn come first.
    let install_blocked = match install_block(&state) {
        block @ Some(InstallBlock::ReadOnly | InstallBlock::Cityhall) => block,
        _ if managed => managed_by,
        _ if instance.is_sandboxed() && !container_running(&id).await => {
            Some(InstallBlock::ContainerNotRunning)
        }
        block => block,
    };
    Json(AgentInstallInfo {
        display_name: crate::acp::display_name_for(&agent)
            .unwrap_or(&agent)
            .to_string(),
        install_command: hint,
        npm_installable,
        current_missing_connector: (current_missing_connector && install_refused.is_none())
            .then_some(true),
        install_refused,
        install_allowed: install_blocked.is_none(),
        install_blocked,
        sandboxed: instance.is_sandboxed(),
        container_install_command,
        doctor_command: pinned
            .filter(|_| managed_by == Some(InstallBlock::AutoInstallOff))
            .map(|adapter| adapter.install_command()),
        managed_by,
        agent,
    })
    .into_response()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallBlock {
    ReadOnly,
    Cityhall,
    SettingOff,
    ContainerNotRunning,
    /// aoe installs its own copy when the Session starts.
    Managed,
    /// aoe runs its own copy, which `acp.auto_install_adapters` off leaves to doctor.
    AutoInstallOff,
    /// aoe runs the copy in `AOE_ACP_ADAPTERS_DIR` and never installs one.
    Prebuilt,
}

/// How a host Session gets its pinned adapter, which is never npm's. A prebuilt dir
/// replaces core's install only.
fn managed_block(adapter: &AdapterRef) -> InstallBlock {
    if matches!(adapter, AdapterRef::Core(_)) && crate::acp::adapters::prebuilt_dir().is_some() {
        InstallBlock::Prebuilt
    } else if crate::session::Config::load_or_warn()
        .acp
        .auto_install_adapters
    {
        InstallBlock::Managed
    } else {
        InstallBlock::AutoInstallOff
    }
}

/// Session-independent refusals of `install-agent`. `install-info` adds the
/// container check, so the web never offers an install that is refused.
fn install_block(state: &AppState) -> Option<InstallBlock> {
    if state.read_only {
        Some(InstallBlock::ReadOnly)
    } else if state.cityhall_mode {
        Some(InstallBlock::Cityhall)
    } else if !crate::session::Config::load_or_warn()
        .acp
        .allow_agent_install
    {
        Some(InstallBlock::SettingOff)
    } else {
        None
    }
}

fn install_gate(state: &AppState) -> Result<(), Response> {
    // Kept in this body, where the read-only admission audit looks for it.
    if let Some(resp) = read_only_block(state) {
        return Err(resp);
    }
    install_block(state).map_or(Ok(()), |block| Err(refusal(block, None)))
}

/// `adapter` names the pinned adapter a managed refusal's recovery targets.
fn refusal(block: InstallBlock, adapter: Option<&AdapterRef>) -> Response {
    match block {
        InstallBlock::ReadOnly => crate::server::api::read_only_response(),
        InstallBlock::Cityhall => crate::server::api::cityhall_response(),
        InstallBlock::SettingOff => api_error(
            StatusCode::FORBIDDEN,
            "install_disabled",
            "Installing agents from the web is off. Enable acp.allow_agent_install (Settings, local only).",
        ),
        InstallBlock::ContainerNotRunning => api_error(
            StatusCode::CONFLICT,
            "container_not_running",
            "The session's sandbox container is not running. Open the session (which starts its container) and try again.",
        ),
        InstallBlock::Managed => api_error(
            StatusCode::BAD_REQUEST,
            "not_npm_installable",
            "aoe installs its own copy of this connector when the Session starts. Retry instead.",
        ),
        InstallBlock::AutoInstallOff => api_error(
            StatusCode::BAD_REQUEST,
            "not_npm_installable",
            format!(
                "aoe runs its own copy of this connector, and acp.auto_install_adapters is off. Run {}, then retry.",
                adapter.map_or_else(
                    || "aoe acp doctor --fix --adapter <adapter>".to_string(),
                    AdapterRef::install_command
                )
            ),
        ),
        InstallBlock::Prebuilt => api_error(
            StatusCode::BAD_REQUEST,
            "not_npm_installable",
            "aoe runs this connector from AOE_ACP_ADAPTERS_DIR. Replace it there, or unset the variable, then retry.",
        ),
    }
}

/// `POST /api/sessions/{id}/acp/install-agent`: install the session's adapter
/// where it runs (host, or inside a sandboxed session's container). Opt-in via
/// `acp.allow_agent_install`; the package comes from a static server-side table or a plugin's
/// approved lock, never from client input.
pub async fn install_agent(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = install_gate(&state) {
        return resp;
    }
    if find_instance(&state, &id).await.is_none() {
        return session_not_found();
    }

    // Held before the adapter resolves, so a wait can't outlast the approval it installs under.
    // The session lock also keeps a same-session spawn from running mid-install.
    let _install_guard = INSTALL_LOCK.lock().await;
    let inst_lock = state.instance_lock(&id).await;
    let _guard = inst_lock.lock().await;
    // An agent switch may have landed during the wait.
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };

    let SessionAdapter { agent, target, .. } = session_adapter(&state, &instance).await;
    let resolved = match target {
        Ok(resolved) => resolved,
        Err(SupervisorError::AgentUnavailable(reason)) => {
            return api_error(StatusCode::BAD_REQUEST, "adapter_refused", reason);
        }
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "agent_resolve_failed",
                format!("could not resolve agent `{agent}`: {e}"),
            );
        }
    };
    let (binary, owner) = &resolved;
    if let Some(owner) = owner.as_ref().filter(|_| !instance.is_sandboxed()) {
        return refusal(managed_block(owner), Some(owner));
    }
    let install = match NpmInstall::of(binary, owner.as_ref()) {
        Ok(install) => install,
        Err(reason) => return api_error(StatusCode::BAD_REQUEST, "adapter_refused", reason),
    };
    let Some(install) = install else {
        let hint =
            crate::acp::install_hints::install_hint_for(binary).unwrap_or("(see project docs)");
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "not_npm_installable",
                "message": format!("`{binary}` cannot be installed via npm from the daemon. Install it manually: {hint}"),
                "install_command": hint,
            })),
        )
            .into_response();
    };

    let installed = if instance.is_sandboxed() {
        let options = launch_options(&instance).await;
        install_in_container(&state, &instance.id, &options, &install, &resolved).await
    } else {
        install_on_host(&install.package).await
    };
    let output = match installed {
        Ok(output) => output,
        Err(resp) => return resp,
    };

    // A host install updates the shared global prefix, so other host sessions
    // parked on this binary can recover. The client respawns this one.
    let mut recovered_sessions = 0;
    if output.status.success() && !instance.is_sandboxed() {
        for other in state
            .acp_supervisor
            .incompatible_sessions_for_binary(binary)
            .await
        {
            if other != id {
                state.acp_supervisor.request_respawn(&other);
                recovered_sessions += 1;
            }
        }
    }

    Json(InstallAgentResponse {
        session_id: id,
        package: install.package,
        success: output.status.success(),
        exit_code: output.status.code(),
        stdout: truncate_install_log(&output.stdout),
        stderr: truncate_install_log(&output.stderr),
        recovered_sessions,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn retained_compatibility_failure_requires_fresh_launch_after_restart() {
        use crate::acp::{event_sender::EventMetadata, event_store::EventStore, Event};
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| c.acp.allow_agent_install = true).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("events.db");
        let open = || {
            Arc::new(
                EventStore::open(
                    &path,
                    0,
                    Arc::new(crate::acp::control_cache::ControlStateCache::new()),
                )
                .unwrap(),
            )
        };
        let mut instance = crate::session::Instance::new("repair", "/tmp/repair");
        instance.id = "repair".into();
        instance.tool = "claude".into();
        let build = |events| {
            crate::server::test_support::build_test_app_state_impl_with_event_store(
                vec![instance.clone()],
                vec![],
                vec![],
                None,
                Some(events),
                |_| {},
                std::convert::identity,
            )
        };
        let state = build(open());
        state
            .acp_event_store
            .record(
                "repair",
                1,
                &Event::IncompatibleAgent {
                    detail: crate::acp::state::StartupErrorDetail::InvalidProxyHello {
                        reason: "old proxy".into(),
                    },
                },
                &EventMetadata::history(),
            )
            .unwrap();
        drop(state);
        let state = build(open());
        assert!(state
            .acp_event_store
            .unassigned_compatibility_failure("repair")
            .unwrap());
        let response = agent_install_info(State(state.clone()), Path("repair".into()))
            .await
            .into_response();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for field in [
            "install_command",
            "container_install_command",
            "doctor_command",
        ] {
            assert!(body[field].is_null(), "{field}: {body}");
        }
        assert_eq!(body["npm_installable"], false);
        let reason = "AoE cannot confirm which connector failed. Start the agent again before installing its connector.";
        assert_eq!(body["install_refused"], reason);
        let response = install_agent(State(state.clone()), Path("repair".into()))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&bytes).unwrap().contains(reason));
        state
            .acp_event_store
            .record(
                "repair",
                2,
                &Event::AcpSessionAssigned {
                    acp_session_id: "fresh".into(),
                    connection_ready: true,
                    native_subject: None,
                },
                &EventMetadata::history(),
            )
            .unwrap();
        assert!(!state
            .acp_event_store
            .unassigned_compatibility_failure("repair")
            .unwrap());
        assert!(session_adapter(&state, &instance).await.target.is_ok());
    }

    #[test]
    #[serial_test::serial]
    fn neutral_boot_repair_refuses_current_override_against_bundled_baseline() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let registry = crate::acp::AgentRegistry::with_defaults();
        let bundled = registry
            .launched_row("opencode", &Default::default())
            .unwrap()
            .spec
            .clone();
        let mut primary = bundled.clone();
        primary.command = "acme-acp".into();
        let mut failed = bundled.clone();
        failed.command = "/opt/previous-opencode".into();
        let mut instance =
            crate::session::Instance::new("fallback-override", "/tmp/fallback-override");
        instance.tool = "opencode".into();
        for command in ["/opt/custom-opencode", "/opt/another-opencode"] {
            instance.command = command.into();
            let error = install_adapter(
                &instance,
                "opencode",
                primary.clone(),
                Some((failed.clone(), Some(bundled.clone()))),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(command), "{error}");
            assert!(error.contains("AoE does not install"), "{error}");
        }
        instance.command = "opencode".into();
        assert_eq!(
            install_adapter(
                &instance,
                "opencode",
                primary,
                Some((failed.clone(), Some(bundled))),
            )
            .unwrap(),
            failed
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn published_proxy_failure_then_reopened_missing_connector_allows_install() {
        use crate::acp::acp_client::{AcpClient, AcpError, IncompatibleAgentError};
        use crate::acp::state::StartupErrorDetail;
        use crate::server::test_support as support;
        use std::os::unix::fs::PermissionsExt;
        use tower::ServiceExt;

        async fn request(
            state: &Arc<AppState>,
            id: &str,
            method: &str,
            route: &str,
        ) -> (StatusCode, serde_json::Value) {
            let response = support::build_router_for_test(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(format!("/api/sessions/{id}/acp/{route}"))
                        .header("host", "127.0.0.1")
                        .extension(axum::extract::ConnectInfo(
                            crate::server::peer::ConnectionPeer::UnixOwner {
                                uid: nix::unistd::geteuid().as_raw(),
                            },
                        ))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap();
            let body = serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| panic!("{status}: {}", String::from_utf8_lossy(&bytes)));
            (status, body)
        }
        async fn info(state: &Arc<AppState>, id: &str) -> serde_json::Value {
            let (status, body) = request(state, id, "GET", "install-info").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        }
        async fn assert_refused(state: &Arc<AppState>, id: &str) {
            let body = info(state, id).await;
            assert_eq!(body["install_refused"], UNKNOWN_REPAIR_TARGET);
            assert_eq!(body["npm_installable"], false);
            assert!(body.get("current_missing_connector").is_none(), "{body}");
            for field in [
                "install_command",
                "container_install_command",
                "doctor_command",
            ] {
                assert!(body[field].is_null(), "{field}: {body}");
            }
            let (status, body) = request(state, id, "POST", "install-agent").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "adapter_refused");
            assert_eq!(body["message"], UNKNOWN_REPAIR_TARGET);
        }
        async fn assert_installed(state: &Arc<AppState>, id: &str, log: &std::path::Path) {
            let (status, body) = request(state, id, "POST", "install-agent").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["success"], true, "{body}");
            assert_eq!(body["package"], "@google/gemini-cli");
            assert_eq!(
                std::fs::read_to_string(log).unwrap(),
                "install\n-g\n@google/gemini-cli\n"
            );
        }
        async fn fail_start(
            state: Arc<AppState>,
            id: &str,
            agent: &str,
            calls: &std::sync::atomic::AtomicUsize,
        ) -> String {
            let before = calls.load(std::sync::atomic::Ordering::SeqCst);
            let response = Box::pin(super::super::worker::spawn_acp(
                State(state),
                Path(id.into()),
                Ok(Json(super::super::worker::SpawnAcpRequest {
                    recovery: None,
                    agent: Some(agent.into()),
                    model: None,
                    additional_dirs: Vec::new(),
                    provider_env: Vec::new(),
                })),
            ))
            .await
            .into_response();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap();
            let body = String::from_utf8(bytes.to_vec()).unwrap();
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                before + 1,
                "start did not reach the launcher: {status}: {body}"
            );
            assert!(!status.is_success(), "{body}");
            body
        }

        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| c.acp.allow_agent_install = true).unwrap();
        // Install probes must never reach the operator's npm, even if a refusal regresses.
        let fake = tempfile::tempdir().unwrap();
        let log = fake.path().join("npm.args");
        let npm = fake.path().join("npm");
        std::fs::write(
            &npm,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
                shell_words::quote(log.to_str().unwrap())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = fake.path().join("podman");
        let runtime_log = fake.path().join("runtime.args");
        std::fs::write(&runtime, format!(
            "#!/bin/sh\ncase \"$*\" in\n*Config.WorkingDir*) exit 0;;\n'container inspect'*) echo true;;\nexec*) printf '%s\\n' \"$@\" > {}; for package do :; done; npm install -g \"$package\";;\n*) exit 1;;\nesac\n",
            shell_words::quote(runtime_log.to_str().unwrap()),
        )).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime = crate::session::config::ContainerRuntimeName::Podman;
        })
        .unwrap();
        let mut paths = vec![fake.path().to_path_buf()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let _path = crate::session::test_support::EnvGuard::set(&[(
            "PATH",
            std::env::join_paths(paths).unwrap(),
        )]);
        let project = tempfile::tempdir().unwrap();
        let mut instance =
            crate::session::Instance::new("repair-publication", project.path().to_str().unwrap());
        instance.tool = "gemini".into();
        instance.command = "gemini".into();
        instance.source_profile = "default".into();
        instance.runtime = crate::session::View::Structured;
        instance.resume_intent =
            crate::session::ResumeIntent::Use("retained-repair-publication".into());
        let id = instance.id.clone();
        support::seed_instances_on_disk_for_test("default", vec![instance.clone()]);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let launched = calls.clone();
        let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, session| {
            let call = launched.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if call != 0 {
                    assert!(
                        config.socket_path.is_some(),
                        "exercise the actual runner path"
                    );
                    assert_eq!(config.spec.command, "gemini");
                    let result = AcpClient::spawn(config, session).await;
                    match &result {
                        Err(AcpError::ConnectorMissing(_)) => {}
                        Err(error) => panic!("expected a missing connector, got {error:?}"),
                        Ok(_) => panic!("expected the missing connector launch to fail"),
                    }
                    return result;
                }
                let detail = StartupErrorDetail::InvalidProxyHello {
                    reason: "fixture proxy hello".into(),
                };
                Err(AcpError::IncompatibleAgent(Box::new(
                    IncompatibleAgentError {
                        message: detail.user_message(),
                        detail,
                    },
                )))
            })
        });
        let events_path = project.path().join("failure-events.db");
        let open_events = || {
            Arc::new(
                crate::acp::event_store::EventStore::open(
                    &events_path,
                    0,
                    Arc::new(crate::acp::control_cache::ControlStateCache::new()),
                )
                .unwrap(),
            )
        };
        let state = support::build_test_app_state_impl_with_event_store(
            vec![instance.clone()],
            vec![],
            vec![],
            None,
            Some(open_events()),
            |_| {},
            |supervisor| supervisor.with_launcher(launcher.clone()),
        );
        support::refresh_canonical_metadata_for_test(&state).await;
        let mut overridden = instance.clone();
        overridden.command = "pi-acp".into();
        assert!(session_adapter(&state, &overridden)
            .await
            .target
            .unwrap_err()
            .to_string()
            .contains("command override"));
        fail_start(state.clone(), &id, "gemini", &calls).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(state
            .acp_event_store
            .unassigned_compatibility_failure(&id)
            .unwrap());
        let body = info(&state, &id).await;
        assert!(
            body["install_refused"].is_null(),
            "fresh proxy remediation: {body}"
        );
        assert_eq!(body["npm_installable"], true);
        assert!(body.get("current_missing_connector").is_none(), "{body}");
        assert!(state
            .acp_supervisor
            .failed_adapter(
                &id,
                "gemini",
                "default",
                project.path(),
                command_override_for_spawn("gemini", "gemini").as_ref()
            )
            .await
            .is_none());
        assert!(state
            .acp_supervisor
            .incompatible_sessions_for_binary("gemini")
            .await
            .is_empty());

        state.instances.write().await[0].command = "gemini --flag".into();
        assert_refused(&state, &id).await;
        assert!(!log.exists(), "changed proxy launch must not invoke npm");
        state.instances.write().await[0].command = "gemini".into();

        // Recreate the supervisor from persisted state, then continue only through that new owner.
        support::drain_runtime_work_for_test(&state).await;
        let retained = crate::session::Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        drop(state);
        let state = support::build_test_app_state_impl_with_event_store(
            vec![retained],
            vec![],
            vec![],
            None,
            Some(open_events()),
            |_| {},
            |supervisor| supervisor.with_launcher(launcher.clone()),
        );
        support::refresh_canonical_metadata_for_test(&state).await;
        assert_refused(&state, &id).await;
        assert!(
            !log.exists() && !runtime_log.exists(),
            "restored-target refusal must not install"
        );

        {
            let _skip_fixed = crate::acp::acp_client::skip_fixed_search_dirs();
            let _missing = crate::session::test_support::EnvGuard::set(&[("PATH", fake.path())]);
            let body = fail_start(state.clone(), &id, "gemini", &calls).await;
            assert!(body.contains("binary `gemini` not found"), "{body}");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(state
            .acp_event_store
            .unassigned_compatibility_failure(&id)
            .unwrap());
        let history = state.acp_event_store.replay_from(&id, 0).unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|row| matches!(
                    &*row.event,
                    crate::acp::state::Event::IncompatibleAgent { .. }
                        | crate::acp::state::Event::AcpSessionAssigned { .. }
                ))
                .count(),
            1,
            "the original compatibility incident is still the only such event"
        );
        assert!(state
            .acp_supervisor
            .incompatible_sessions_for_binary("gemini")
            .await
            .is_empty());
        let body = info(&state, &id).await;
        assert!(body["install_refused"].is_null(), "{body}");
        assert_eq!(body["install_allowed"], true, "{body}");
        assert_eq!(body["npm_installable"], true, "{body}");
        assert_eq!(body["current_missing_connector"], true, "{body}");
        assert_eq!(
            body["install_command"],
            "npm install -g @google/gemini-cli  (then `gemini --acp`)"
        );
        assert!(!log.exists());
        assert_installed(&state, &id, &log).await;
        std::fs::remove_file(&log).unwrap();

        // Exercise the sandbox installer with the same identified connector.
        let sandbox = crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "fixture".into(),
            container_name: "fixture-repair-container".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        support::drain_runtime_work_for_test(&state).await;
        // Exercise the sandbox installer without rewriting the retained host launch on disk.
        state
            .instances
            .write()
            .await
            .iter_mut()
            .find(|row| row.id == id)
            .unwrap()
            .sandbox_info = Some(sandbox);
        let body = info(&state, &id).await;
        assert!(body["install_refused"].is_null(), "{body}");
        assert_eq!(body["current_missing_connector"], true, "{body}");
        assert!(
            body["container_install_command"]
                .as_str()
                .unwrap()
                .ends_with("sh gemini @google/gemini-cli"),
            "{body}"
        );
        assert_installed(&state, &id, &log).await;
        let executed = std::fs::read_to_string(&runtime_log).unwrap();
        assert!(
            executed.ends_with("sh\ngemini\n@google/gemini-cli\n"),
            "{executed}"
        );
        std::fs::remove_file(&log).unwrap();
        std::fs::remove_file(&runtime_log).unwrap();
        crate::session::Storage::open_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows.iter_mut().find(|row| row.id == id).unwrap().command = "gemini --flag".into();
                Ok(())
            })
            .unwrap();
        support::accept_runtime_read_cache_for_test(&state).await;
        assert_refused(&state, &id).await;
        assert!(!log.exists() && !runtime_log.exists());
        drop(state);

        // Give the override story its own originally admitted retained target. Changing the
        // command of an already-pending native attempt is not authority to launch a new target.
        let mut override_instance = crate::session::Instance::new(
            "override-repair-publication",
            project.path().to_str().unwrap(),
        );
        override_instance.tool = "gemini".into();
        override_instance.command = "pi-acp".into();
        override_instance.source_profile = "default".into();
        override_instance.runtime = crate::session::View::Structured;
        override_instance.resume_intent =
            crate::session::ResumeIntent::Use("retained-override-repair".into());
        let override_id = override_instance.id.clone();
        crate::session::Storage::open_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows.push(override_instance.clone());
                Ok(())
            })
            .unwrap();
        let override_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let override_launched = override_calls.clone();
        let override_launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, _| {
            assert_eq!(config.spec.command, "pi-acp");
            override_launched.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                let detail = StartupErrorDetail::MissingAgentInfo {
                    expected_package: "pi-acp".into(),
                    required: None,
                    install_command: "npm install -g pi-acp".into(),
                    auto_install: false,
                };
                Err(AcpError::IncompatibleAgent(Box::new(
                    IncompatibleAgentError {
                        message: detail.user_message(),
                        detail,
                    },
                )))
            })
        });
        let override_state =
            support::build_test_app_state_with_launcher(vec![override_instance], override_launcher);
        support::refresh_canonical_metadata_for_test(&override_state).await;
        fail_start(
            override_state.clone(),
            &override_id,
            "gemini",
            &override_calls,
        )
        .await;
        assert_eq!(override_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            override_state
                .acp_supervisor
                .failed_adapter(
                    &override_id,
                    "gemini",
                    "default",
                    project.path(),
                    command_override_for_spawn("gemini", "pi-acp").as_ref(),
                )
                .await
                .unwrap()
                .spec
                .command,
            "pi-acp"
        );
        support::drain_runtime_work_for_test(&override_state).await;
        for command in ["pi-acp", "codex-acp", "gemini", "gemini --flag"] {
            crate::session::Storage::open_unwatched("default")
                .unwrap()
                .update(|rows, _| {
                    rows.iter_mut()
                        .find(|row| row.id == override_id)
                        .unwrap()
                        .command = command.into();
                    Ok(())
                })
                .unwrap();
            support::accept_runtime_read_cache_for_test(&override_state).await;
            let body = info(&override_state, &override_id).await;
            if command.starts_with("gemini") {
                assert_eq!(body["install_refused"], UNKNOWN_REPAIR_TARGET, "{body}");
            } else {
                assert!(
                    body["install_refused"]
                        .as_str()
                        .unwrap()
                        .contains("command override"),
                    "{body}"
                );
            }
            for field in [
                "install_command",
                "container_install_command",
                "doctor_command",
            ] {
                assert!(body[field].is_null(), "{field}: {body}");
            }
            assert_eq!(
                install_agent(State(override_state.clone()), Path(override_id.clone()))
                    .await
                    .into_response()
                    .status(),
                StatusCode::BAD_REQUEST
            );
            assert!(
                !log.exists(),
                "changed/restored override must not install the stale Pi target"
            );
        }
        drop(override_state);

        let alias = "repair-alias";
        let set_base = |base: &str| {
            crate::session::config::update_config(|c| {
                c.session.agent_detect_as.insert(alias.into(), base.into());
            })
            .unwrap();
        };
        set_base("gemini");
        let mut instance =
            crate::session::Instance::new("alias-repair", project.path().to_str().unwrap());
        instance.tool = "gemini".into();
        instance.command = "gemini".into();
        instance.agent_name = Some(alias.into());
        instance.source_profile = "default".into();
        instance.runtime = crate::session::View::Structured;
        instance.resume_intent = crate::session::ResumeIntent::Use("retained-alias-repair".into());
        let id = instance.id.clone();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let launched = calls.clone();
        let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, _| {
            assert_eq!(config.agent_key, alias);
            assert_eq!(config.spec.command, "gemini");
            launched.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                let detail = StartupErrorDetail::MissingAgentInfo {
                    expected_package: "@google/gemini-cli".into(),
                    required: None,
                    install_command: "npm install -g @google/gemini-cli".into(),
                    auto_install: false,
                };
                Err(AcpError::IncompatibleAgent(Box::new(
                    IncompatibleAgentError {
                        message: detail.user_message(),
                        detail,
                    },
                )))
            })
        });
        let state = support::build_test_app_state_with_launcher(vec![instance], launcher);
        support::seed_native_rows_for_test(&state).await;
        fail_start(state.clone(), &id, alias, &calls).await;
        assert!(state
            .acp_event_store
            .unassigned_compatibility_failure(&id)
            .unwrap());
        let body = info(&state, &id).await;
        assert_eq!(body["npm_installable"], true);
        assert!(body.get("current_missing_connector").is_none(), "{body}");
        assert_installed(&state, &id, &log).await;
        std::fs::remove_file(&log).unwrap();
        set_base("codex");
        assert_refused(&state, &id).await;
        assert!(
            !log.exists(),
            "changed alias must not install the stale Gemini target"
        );
    }

    /// The banner's install command and Agent name come from the session's
    /// resolved adapter, not the session's tool or a hardcoded Claude package.
    #[tokio::test]
    #[serial_test::serial]
    async fn install_info_describes_the_sessions_adapter() {
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _guard = crate::session::test_support::isolate_app_dir();
        let plugin_dir = crate::plugin::plugins_dir().unwrap().join("acme.zeta");
        for dir in ["bin", "adapter"] {
            std::fs::create_dir_all(plugin_dir.join(dir)).unwrap();
        }
        std::fs::write(plugin_dir.join("bin/proxy"), "").unwrap();
        let package_json = "{\n\"dependencies\": {\"@acme/claude-agent-acp\": \"9.8.7\"}}";
        std::fs::write(plugin_dir.join("adapter/package.json"), package_json).unwrap();
        let lock = serde_json::json!({"lockfileVersion": 3, "packages": {
            "": {"dependencies": {"@acme/claude-agent-acp": "9.8.7"}},
            "node_modules/@acme/claude-agent-acp": {
                "version": "9.8.7",
                "resolved": "https://registry.npmjs.org/@acme/claude-agent-acp/-/claude-agent-acp-9.8.7.tgz",
                "integrity": "sha512-a",
                "bin": {"claude-agent-acp": "dist/cli.js"},
            },
        }})
        .to_string();
        let lock_path = plugin_dir.join("adapter/package-lock.json");
        std::fs::write(&lock_path, &lock).unwrap();
        crate::session::test_support::install_agent_plugin(
            "acme.zeta",
            r#"
id = "acme.zeta"
name = "Zeta"
version = "1.0.0"
api_version = 37
capabilities = ["acp.agent.provide"]
[[agent_integrations]]
tool = "zeta"
[agent_integrations.acp]
id = "zeta"
display_name = "Zeta"
failure_policy = "refuse"
[agent_integrations.acp.proxy]
command = "bin/proxy"
protocol_version = 2
primitive_schema_version = 4
[agent_integrations.acp.adapter]
upstream_package = "@acme/claude-agent-acp"
upstream_pin = "9.8.7"
package_dir = "adapter"
"#,
        );
        let session = |id: &str, tool: &str, agent: Option<&str>, sandboxed: bool| {
            let mut inst = crate::session::Instance::new(id, "/tmp/aoe-install-info");
            inst.id = id.to_string();
            inst.tool = tool.to_string();
            inst.agent_name = agent.map(str::to_string);
            inst.sandbox_info = sandboxed.then(|| crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "ubuntu:latest".to_string(),
                container_name: format!("aoe-{id}"),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            inst
        };
        let state = crate::server::test_support::build_test_app_state(vec![
            session("claude", "claude", None, false),
            session("opencode", "opencode", None, false),
            session("override", "claude", Some("codex"), false),
            session("custom", "claude", Some("my-wrapper"), false),
            session("sandboxed", "claude", None, true),
            session("plugin", "zeta", Some("zeta"), true),
            {
                let mut wrapped = session("wrapped", "opencode", None, true);
                wrapped.command = "/opt/my-opencode acp".to_string();
                wrapped
            },
        ]);
        let fetch = |state: Arc<AppState>, id: &'static str| async move {
            let resp = agent_install_info(State(state), Path(id.to_string()))
                .await
                .into_response();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            (status, body)
        };
        let get = |id: &'static str| fetch(state.clone(), id);
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime = crate::session::config::ContainerRuntimeName::Podman
        })
        .unwrap();
        let in_container = format!(
            "podman exec -w /workspace/aoe-install-info aoe-sandbox-sandboxe sh -c {} sh claude-agent-acp {}",
            shell_words::quote(CONTAINER_INSTALL_SCRIPT),
            crate::acp::adapters::pinned_npm_spec("claude-agent-acp").unwrap()
        );
        // Installs are off; the sandboxed session's container never ran, which wins, and aoe
        // installs its own copy of a pinned adapter for a host Session.
        for (id, agent, name, command, npm, sandboxed, container) in [
            ("claude", "claude", "Claude Code", None, false, false, None),
            (
                "opencode",
                "opencode",
                "OpenCode",
                crate::acp::install_hints::install_hint_for("opencode"),
                false,
                false,
                None,
            ),
            ("override", "codex", "Codex", None, false, false, None),
            (
                "custom",
                "my-wrapper",
                "my-wrapper",
                None,
                false,
                false,
                None,
            ),
            (
                "sandboxed",
                "claude",
                "Claude Code",
                crate::acp::install_hints::install_hint_for("claude-agent-acp"),
                true,
                true,
                Some(in_container.as_str()),
            ),
        ] {
            let (status, body) = get(id).await;
            assert_eq!(status, StatusCode::OK, "{id}: {body}");
            assert_eq!(
                body,
                serde_json::json!({
                    "agent": agent,
                    "display_name": name,
                    "install_command": command,
                    "npm_installable": npm,
                    "install_refused": null,
                    "install_allowed": false,
                    "install_blocked": match (sandboxed, agent) {
                        (true, _) => "container_not_running",
                        (false, "claude" | "codex") => "managed",
                        (false, _) => "setting_off",
                    },
                    "sandboxed": sandboxed,
                    "container_install_command": container,
                    "managed_by": (!sandboxed && matches!(agent, "claude" | "codex")).then_some("managed"),
                    "doctor_command": null,
                }),
                "{id}"
            );
        }

        // A plugin's adapter comes from its approved lock, and core's hint for a binary of the
        // same name never shows.
        let (_, body) = get("plugin").await;
        assert_eq!(body["npm_installable"], true, "{body}");
        assert_eq!(body["install_command"], serde_json::json!(null));
        let command = body["container_install_command"].as_str().unwrap();
        for part in [
            format!("cat {}; }} | podman exec -i ", lock_path.display()),
            " acme.zeta/zeta node_modules/@acme/claude-agent-acp/dist/cli.js claude-agent-acp "
                .to_string(),
            " \"$v\" @acme/claude-agent-acp@9.8.7 && podman exec ".to_string(),
        ] {
            assert!(command.contains(&part), "{part}: {command}");
        }
        assert!(!command.contains(" '' \"$v\""), "{command}");
        assert!(
            command.contains(" sh aoe-connector-") && !command.contains(" sh claude-agent-acp "),
            "the image's copy keeps its name: {command}"
        );
        // The install runs where the launch does, on the PATH it sets, not the container's own.
        let mut on_path = session("plugin", "zeta", Some("zeta"), true);
        on_path.sandbox_info.as_mut().unwrap().extra_env = Some(vec!["PATH=/opt/bin:/bin".into()]);
        on_path.sandbox_info.as_mut().unwrap().container_workdir = Some("/work".into());
        let options = launch_options(&on_path).await;
        assert_eq!(
            exec_argv("plugin", &options, true, &["sh".to_string()])[1..7],
            ["exec", "-i", "-w", "/work", "-e", "PATH=/opt/bin:/bin"]
        );

        // A command override is what a restart runs, so the row's package would change nothing.
        let (_, body) = get("wrapped").await;
        assert_eq!(body["npm_installable"], false, "{body}");
        assert_eq!(body["container_install_command"], serde_json::json!(null));
        let refused = body["install_refused"].as_str().unwrap();
        assert!(refused.contains("`/opt/my-opencode`"), "{refused}");

        // A plugin turned off, or a command taking its place, while npm runs keeps the install
        // from going live.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let fake = tempfile::tempdir().unwrap();
            let dir = fake.path();
            let script = format!(
                "#!/bin/sh\ncd '{}'\n\
                 step() {{ [ \"$(cat hold)\" = \"$1\" ] || return 0; : > held; while [ ! -e go ]; do sleep 0.01; done; }}\n\
                 case \"$*\" in\n*Config.WorkingDir*) ;;\n'container inspect'*) echo true;;\n\
                 'exec -i'*) cat >/dev/null; step npm;;\n\
                 *'npm install -g'*) step npm;;\n\
                 *' timeout 30 '*) echo \"$*\" >> after; step switch;;\n\
                 *) echo \"$*\" >> after;;\nesac\n",
                dir.display()
            );
            std::fs::write(dir.join("podman"), script).unwrap();
            std::fs::set_permissions(dir.join("podman"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let path = std::env::var_os("PATH").unwrap();
            let paths = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&path));
            let _path = crate::session::test_support::EnvGuard::set(&[(
                "PATH",
                std::env::join_paths(paths).unwrap(),
            )]);
            crate::session::config::update_config(|c| c.acp.allow_agent_install = true).unwrap();
            let turn_off = || crate::plugin::install::set_enabled("acme.zeta", false).unwrap();
            let turn_on = || crate::plugin::install::set_enabled("acme.zeta", true).unwrap();
            let take_over = || {
                crate::session::config::update_config(|c| {
                    c.session.agent_acp_cmd.insert("zeta".into(), "mine".into());
                })
                .unwrap();
            };
            let give_back = || {
                crate::session::config::update_config(|c| c.session.agent_acp_cmd.clear()).unwrap()
            };
            let environment = |entries: Vec<String>| {
                crate::session::config::update_config(|c| c.sandbox.environment = entries).unwrap()
            };
            let default_env = crate::session::Config::load_or_warn().sandbox.environment;
            let move_path = || environment(vec!["PATH=/opt/other/bin".into()]);
            let restore_path = || environment(default_env.clone());
            let set_session_env = |env: Option<Vec<String>>| {
                let mut rows = state.instances.try_write().unwrap();
                let row = rows.iter_mut().find(|row| row.id == "plugin").unwrap();
                row.sandbox_info.as_mut().unwrap().extra_env = env;
            };
            let move_session_path = || set_session_env(Some(vec!["PATH=/opt/own/bin".into()]));
            let restore_session_path = || set_session_env(None);
            let nothing = || {};
            let conflict = StatusCode::CONFLICT;
            // Session, the step held, a change and its undo, and the answer.
            type Race<'a> = (&'a str, &'a str, &'a dyn Fn(), &'a dyn Fn(), StatusCode);
            let changes: [Race; 8] = [
                ("plugin", "npm", &turn_off, &turn_on, conflict),
                ("plugin", "npm", &take_over, &give_back, conflict),
                ("plugin", "npm", &move_path, &restore_path, conflict),
                (
                    "plugin",
                    "npm",
                    &move_session_path,
                    &restore_session_path,
                    conflict,
                ),
                // A bundled connector has no staged step, but its install is refused alike.
                ("sandboxed", "npm", &move_path, &restore_path, conflict),
                // Settings can still be written while the switch runs.
                ("plugin", "switch", &move_path, &restore_path, conflict),
                // An unchanged Session is not refused.
                ("plugin", "switch", &nothing, &nothing, StatusCode::OK),
                ("sandboxed", "npm", &nothing, &nothing, StatusCode::OK),
            ];
            for (case, (id, hold, change, undo, expected)) in changes.into_iter().enumerate() {
                for file in ["held", "go", "after"] {
                    _ = std::fs::remove_file(dir.join(file));
                }
                std::fs::write(dir.join("hold"), hold).unwrap();
                let installing = tokio::spawn(install_agent(State(state.clone()), Path(id.into())));
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while !dir.join("held").exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("no {hold} step for {id}, case {case}"));
                change();
                std::fs::write(dir.join("go"), "").unwrap();
                let response = installing.await.unwrap().into_response();
                assert_eq!(response.status(), expected, "case {case}: {id}");
                let after = std::fs::read_to_string(dir.join("after")).unwrap_or_default();
                let published = after.contains(" timeout 30 ");
                assert_eq!(
                    published,
                    id == "plugin" && (hold == "switch" || expected == StatusCode::OK),
                    "case {case}: {after}"
                );
                undo();
            }
            crate::session::config::update_config(|c| c.acp.allow_agent_install = false).unwrap();
        }

        // An approval withdrawn during npm keeps the install from going live.
        let instance = session("plugin", "zeta", Some("zeta"), true);
        let Ok((_, Some(AdapterRef::Plugin(adapter)))) =
            session_adapter(&state, &instance).await.target
        else {
            panic!("the plugin owns the adapter");
        };
        // A toggle waits for the publish that holds the approval.
        let held = adapter.hold_approval().unwrap();
        assert!(crate::plugin::install::set_enabled("acme.zeta", false).is_err());
        drop(held);
        let entry = crate::session::config::update_config(|c| c.plugins.remove("acme.zeta"))
            .unwrap()
            .unwrap();
        assert!(adapter.hold_approval().is_err());
        crate::session::config::update_config(|c| c.plugins.insert("acme.zeta".into(), entry))
            .unwrap();
        std::fs::write(&lock_path, lock.replace("sha512-a", "sha512-b")).unwrap();
        let (_, body) = get("plugin").await;
        assert_eq!(body["npm_installable"], false, "unapproved lock: {body}");
        assert_eq!(body["container_install_command"], serde_json::json!(null));
        let refused = body["install_refused"].as_str().unwrap();
        assert!(refused.contains("aoe plugin update acme.zeta"), "{refused}");
        // A custom command launches instead of the plugin's row, so nothing here is the plugin's.
        crate::session::config::update_config(|c| {
            c.session
                .agent_acp_cmd
                .insert("zeta".into(), "claude-agent-acp --mine".into());
        })
        .unwrap();
        let (_, body) = get("plugin").await;
        assert_eq!(body["npm_installable"], false, "custom command: {body}");
        assert_eq!(body["install_refused"], serde_json::json!(null));

        // Where aoe can't install its copy itself, the screen names the manual step.
        crate::session::config::update_config(|c| c.acp.auto_install_adapters = false).unwrap();
        let (_, body) = get("override").await;
        assert_eq!(body["install_blocked"], "auto_install_off");
        assert_eq!(
            body["doctor_command"],
            "aoe acp doctor --fix --adapter @aoe:codex-acp"
        );
        let prebuilt = tempfile::tempdir().unwrap();
        let _prebuilt = crate::session::test_support::EnvGuard::set(&[(
            "AOE_ACP_ADAPTERS_DIR",
            prebuilt.path(),
        )]);
        assert_eq!(get("claude").await.1["install_blocked"], "prebuilt");
        drop(_prebuilt);

        assert_eq!(get("missing").await.0, StatusCode::NOT_FOUND);

        // `install_allowed` is false exactly where `install-agent` refuses.
        let structured_session = |id, tool, agent, sandboxed| {
            let mut inst = session(id, tool, agent, sandboxed);
            inst.runtime = crate::session::View::Structured;
            inst
        };
        let cityhall = crate::server::test_support::build_test_app_state_cityhall(vec![
            structured_session("opencode", "opencode", None, false),
            structured_session("sandboxed", "claude", None, true),
        ]);
        let read_only = crate::server::test_support::build_test_app_state_configured(
            vec![
                session("opencode", "opencode", None, false),
                session("sandboxed", "claude", None, true),
            ],
            |state| state.read_only = true,
        );
        // install-info names a stopped container first; install-agent still refuses for the setting.
        for (label, setting, state, id, blocked) in [
            (
                "setting off",
                false,
                state.clone(),
                "opencode",
                Some("setting_off"),
            ),
            (
                "setting off, stopped container",
                false,
                state.clone(),
                "sandboxed",
                Some("container_not_running"),
            ),
            ("setting on", true, state.clone(), "opencode", None),
            (
                "CityHall",
                true,
                cityhall.clone(),
                "opencode",
                Some("cityhall"),
            ),
            (
                "CityHall, stopped container",
                true,
                cityhall,
                "sandboxed",
                Some("cityhall"),
            ),
            (
                "read-only",
                true,
                read_only.clone(),
                "opencode",
                Some("read_only"),
            ),
            (
                "read-only, stopped container",
                true,
                read_only,
                "sandboxed",
                Some("read_only"),
            ),
        ] {
            crate::session::config::update_config(|c| c.acp.allow_agent_install = setting).unwrap();
            let body = fetch(state.clone(), id).await.1;
            let allowed = blocked.is_none();
            assert_eq!(body["install_allowed"], allowed, "{label}");
            assert_eq!(
                body["install_blocked"],
                serde_json::json!(blocked),
                "{label}"
            );
            if !allowed {
                let refused = install_agent(State(state), Path(id.to_string()))
                    .await
                    .into_response();
                assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{label}");
            }
        }

        // An observer dashboard still learns that aoe owns a pinned adapter (installs are
        // still off from above).
        let observer = crate::server::test_support::build_test_app_state_configured(
            vec![session("claude", "claude", None, false)],
            |state| state.read_only = true,
        );
        let body = fetch(observer, "claude").await.1;
        assert_eq!(body["install_blocked"], "read_only");
        assert_eq!(body["managed_by"], "auto_install_off");

        // The loop leaves the setting on. A host Session never gets a global copy of a
        // pinned adapter, and a stopped container still refuses.
        let host = install_agent(State(state.clone()), Path("claude".to_string()))
            .await
            .into_response();
        assert_eq!(
            host.status(),
            StatusCode::BAD_REQUEST,
            "host pinned adapter"
        );
        let host = axum::body::to_bytes(host.into_body(), 4096).await.unwrap();
        let host: serde_json::Value = serde_json::from_slice(&host).unwrap();
        assert_eq!(host["error"], "not_npm_installable");
        let body = fetch(state.clone(), "sandboxed").await.1;
        assert_eq!(body["install_allowed"], false, "stopped container");
        assert_eq!(body["install_blocked"], "container_not_running");
        let refused = install_agent(State(state), Path("sandboxed".to_string()))
            .await
            .into_response();
        assert_eq!(refused.status(), StatusCode::CONFLICT, "stopped container");
        let refused = axum::body::to_bytes(refused.into_body(), 4096)
            .await
            .unwrap();
        let refused: serde_json::Value = serde_json::from_slice(&refused).unwrap();
        assert_eq!(refused["error"], "container_not_running");
    }

    /// A takeover that refuses to run, here for a changed lock, gives its reason in place of any
    /// install command: the dashboard fell back to a saved command for core's own package.
    #[tokio::test]
    #[serial_test::serial]
    async fn install_info_gives_the_reason_a_takeover_refuses() {
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _guard = crate::session::test_support::isolate_app_dir();
        let dir = crate::plugin::plugins_dir().unwrap().join("aoe.claude");
        for sub in ["bin", "adapter"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("bin/proxy"), "").unwrap();
        for file in ["package.json", "package-lock.json"] {
            std::fs::write(dir.join("adapter").join(file), "{}").unwrap();
        }
        crate::session::test_support::install_agent_plugin(
            "aoe.claude",
            r#"
id = "aoe.claude"
name = "Claude"
version = "1.0.0"
api_version = 37
capabilities = ["acp.agent.provide"]
[[agent_integrations]]
tool = "claude"
[agent_integrations.acp]
id = "claude"
display_name = "Claude"
failure_policy = "refuse"
[agent_integrations.acp.proxy]
command = "bin/proxy"
protocol_version = 2
primitive_schema_version = 4
[agent_integrations.acp.adapter]
upstream_package = "@acme/claude-agent-acp"
upstream_pin = "9.8.7"
package_dir = "adapter"
[agent_integrations.acp.env]
allowlist = ["ZZ_KEY"]
"#,
        );
        std::fs::write(dir.join("adapter/package-lock.json"), "{ }").unwrap();
        crate::plugin::reload_registry();
        let mut session = crate::session::Instance::new("s", "/tmp/aoe-install-refused");
        session.id = "s".into();
        session.tool = "claude".into();
        let state = crate::server::test_support::build_test_app_state(vec![session]);
        let info = || async {
            let resp = agent_install_info(State(state.clone()), Path("s".to_string()))
                .await
                .into_response();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let body = info().await;
        let refused = body["install_refused"].as_str().expect("a reason");
        assert!(
            refused.contains("aoe plugin update aoe.claude"),
            "{refused}"
        );
        assert_eq!(body["npm_installable"], false);
        assert_eq!(body["install_command"], serde_json::json!(null));

        crate::session::config::update_config(|c| {
            c.session
                .agent_acp_cmd
                .insert("claude".into(), "mine".into());
        })
        .unwrap();
        assert_eq!(info().await["install_refused"], serde_json::json!(null));
    }

    #[cfg(unix)]
    fn link_node(bin: &std::path::Path) {
        std::fs::create_dir_all(bin).unwrap();
        std::os::unix::fs::symlink(
            which::which("node").expect("stage validation requires Node.js"),
            bin.join("node"),
        )
        .unwrap();
    }

    /// A relative PATH entry resolves from the directory, so both must name the restart's.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn an_install_runs_in_the_live_directory_a_restart_adopts() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime = crate::session::config::ContainerRuntimeName::Podman
        })
        .unwrap();
        let fake = tempfile::tempdir().unwrap();
        let live = fake.path().join("live");
        let stale = fake.path().join("stale");
        for root in [&live, &stale] {
            std::fs::create_dir_all(root.join("bin")).unwrap();
            for name in ["npm", "zeta"] {
                let file = root.join("bin").join(name);
                std::fs::write(&file, "#!/bin/sh\necho /other/prefix\n").unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let podman = fake.path().join("podman");
        std::fs::write(&podman, format!("#!/bin/sh\necho '{}'\n", live.display())).unwrap();
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var_os("PATH").unwrap();
        let paths = std::iter::once(fake.path().to_path_buf()).chain(std::env::split_paths(&path));
        let path = std::env::join_paths(paths).unwrap();
        let _path = crate::session::test_support::EnvGuard::set(&[("PATH", path)]);
        let mut legacy = crate::session::Instance::new("legacy", "/tmp/aoe-legacy");
        legacy.sandbox_info = Some(
            serde_json::from_value(serde_json::json!({
                "enabled": true,
                "image": "i",
                "container_name": "c",
                "container_workdir": stale,
                "extra_env": ["PATH=bin:/usr/bin:/bin"],
            }))
            .unwrap(),
        );

        let options = launch_options(&legacy).await;

        legacy.adopt_live_container_workdir();
        assert_eq!(legacy.container_workdir(), live.to_string_lossy());
        let destination = |cwd: &str| {
            let output = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    concat!(container_prefix!(), r#"printf '%s\n' "$p""#),
                    "sh",
                    "zeta",
                ])
                .current_dir(cwd)
                .env("PATH", options[3].strip_prefix("PATH=").unwrap())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            std::fs::canonicalize(String::from_utf8(output.stdout).unwrap().trim_end()).unwrap()
        };
        let installed = destination(&options[1]);
        assert_eq!(installed, destination(&legacy.container_workdir()));
        assert_eq!(installed, live.canonicalize().unwrap());
    }

    /// The install lands where PATH finds it first, in the layouts sandbox images use.
    #[cfg(unix)]
    #[test]
    fn container_install_lands_where_path_finds_it() {
        use std::os::unix::fs::PermissionsExt;
        let package_json = r#"{"dependencies":{"pkg":"1.0.0"}}"#;
        let core = NpmInstall {
            binary: "zeta".to_string(),
            package: "pkg@1.0.0".to_string(),
            plugin: None,
        };
        let plugin = NpmInstall {
            binary: "own-zeta".to_string(),
            package: "pkg@1.0.0".to_string(),
            plugin: Some(PluginLock {
                key: "acme.zeta/zeta".to_string(),
                bin: "node_modules/pkg/cli.js".to_string(),
                image_binary: "zeta".to_string(),
                dir: Default::default(),
                stdin: format!("{package_json}\nthe lock\n").into_bytes(),
            }),
        };
        // (layout, npm's prefix, npm, the adapter's copy, PATH, where the install goes)
        for (layout, npm_prefix, npm, copy, path, want) in [
            (
                "image link",
                "usr",
                "usr/bin/npm",
                "local/bin/zeta",
                &["local/bin", "usr/bin"][..],
                "local",
            ),
            (
                "no copy",
                "usr",
                "usr/bin/npm",
                "",
                &["local/bin", "usr/bin"],
                "usr",
            ),
            (
                "usrmerge alias",
                "usr",
                "usr/bin/npm",
                "usr/bin/zeta",
                &["bin"],
                "usr",
            ),
            (
                "usrmerge npm only",
                "usr",
                "usr/bin/npm",
                "",
                &["bin"],
                "usr",
            ),
            (
                "usrmerge before copy",
                "usr",
                "usr/bin/npm",
                "local/bin/zeta",
                &["bin", "local/bin"],
                "usr",
            ),
            (
                "usrmerge after copy",
                "usr",
                "usr/bin/npm",
                "local/bin/zeta",
                &["local/bin", "bin"],
                "local",
            ),
            (
                "nvm off PATH",
                "nvm",
                "home/bin/npm",
                "",
                &["home/bin", "usr/bin"],
                "home",
            ),
            (
                "own prefix first",
                "own",
                "local/bin/npm",
                "local/bin/zeta",
                &["own/bin", "local/bin"],
                "own",
            ),
            (
                "npm shim, image copy",
                "asdf/node",
                "shims/npm",
                "local/bin/zeta",
                &["shims", "local/bin"],
                "local",
            ),
            (
                "npm shim",
                "asdf/node",
                "shims/npm",
                "",
                &["shims", "usr/bin"],
                "asdf/node",
            ),
            (
                "npm shim, adapter shim",
                "asdf/node",
                "shims/npm",
                "shims/zeta",
                &["shims", "usr/bin"],
                "asdf/node",
            ),
            (
                "copy outside a bin dir",
                "usr",
                "usr/bin/npm",
                "tools/zeta",
                &["tools", "usr/bin"],
                "usr",
            ),
            (
                "copy next to an npm shim",
                "asdf/node",
                "shims/npm",
                "shims/zeta",
                &["shims", "usr/bin"],
                "asdf/node",
            ),
            (
                "untidy entry",
                "usr",
                "usr/bin/npm",
                "local/bin/zeta",
                &["local//./bin/././/", "usr/bin"],
                "local",
            ),
            (
                "relative bin",
                "usr",
                "usr/bin/npm",
                "bin/zeta",
                &["./bin", "usr/bin"],
                ".",
            ),
            // The copy is in the launch directory, which a last empty entry names.
            (
                "trailing colon",
                "asdf/node",
                "shims/npm",
                "local/bin/zeta",
                &["shims", "usr/bin"],
                "local",
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let at = |rel: &str| root.path().join(rel);
            let shown = match want {
                "." => root.path().to_path_buf(),
                _ => at(want),
            };
            let copy_script = match layout {
                "npm shim, adapter shim" => "#!/bin/sh\nexec asdf exec \"zeta\" \"$@\"\n",
                _ => "#!/bin/sh\n",
            };
            let npm_script = format!(
                "#!/bin/sh\ncase $1 in prefix) echo '{}';; config) echo npmrc;; \
                 ci) mkdir -p node_modules/pkg; printf '#!/bin/sh\\necho ran' > node_modules/pkg/cli.js; \
                 echo '{{\"name\":\"pkg\",\"version\":\"1.0.0\",\"bin\":{{\"zeta\":\"cli.js\"}}}}' > node_modules/pkg/package.json;; \
                 *) echo \"$*\"; mkdir -p \"$7/bin\"; echo '#!/bin/sh' > \"$7/bin/zeta\"; \
                 chmod +x \"$7/bin/zeta\";; esac\n",
                at(npm_prefix).display()
            );
            for (rel, script) in [(npm, npm_script.as_str()), (copy, copy_script)] {
                if !rel.is_empty() {
                    std::fs::create_dir_all(at(rel).parent().unwrap()).unwrap();
                    std::fs::write(at(rel), script).unwrap();
                    let mode = std::fs::Permissions::from_mode(0o755);
                    std::fs::set_permissions(at(rel), mode).unwrap();
                }
            }
            if layout.starts_with("usrmerge") {
                std::os::unix::fs::symlink("usr/bin", at("bin")).unwrap();
            }
            link_node(&at("test-tools"));
            let mut path = std::env::join_paths(
                path.iter()
                    // A relative entry stays as a sandbox environment would spell it.
                    .map(|dir| match dir.starts_with('.') {
                        true => std::path::PathBuf::from(dir),
                        false => at(dir),
                    })
                    .chain([at("test-tools"), "/usr/bin".into(), "/bin".into()]),
            )
            .unwrap();
            let cwd = match layout {
                "trailing colon" => {
                    path.push(":");
                    at("local/bin")
                }
                _ => root.path().to_path_buf(),
            };
            // The shim's own bin dir is off PATH, so a plain link there can't be found.
            let found = want != "asdf/node";
            // npm can't replace a copy outside a `bin` dir, so a core install reports it.
            let core_ok = !matches!(
                layout,
                "npm shim" | "copy outside a bin dir" | "copy next to an npm shim"
            );
            let run = |args: &[String], stdin: &[u8], ok: bool| {
                use std::io::{Seek, Write};
                let mut input = tempfile::tempfile().unwrap();
                input.write_all(stdin).unwrap();
                input.rewind().unwrap();
                let output = std::process::Command::new("/bin/sh")
                    .args(args)
                    .env("PATH", &path)
                    .current_dir(&cwd)
                    // bash as `sh` names a symlinked directory the way `PWD` does.
                    .env("PWD", &cwd)
                    .stdin(input)
                    .output()
                    .unwrap();
                assert_eq!(output.status.success(), ok, "{layout}: {output:?}");
                String::from_utf8(output.stdout).unwrap()
            };
            assert_eq!(
                run(&core.steps("")[0][1..], b"", core_ok),
                format!(
                    "install -g --force --globalconfig npmrc --prefix {} pkg@1.0.0\n",
                    shown.display()
                ),
                "{layout}"
            );
            // The second install replaces the first, and neither the image's copy.
            let image_copy = || std::fs::read_to_string(at(copy)).ok();
            let untouched = image_copy();
            let stdin = &plugin.plugin.as_ref().unwrap().stdin;
            let mut before = None;
            for version in ["v1", "v2"] {
                let steps = plugin.steps(version);
                // Files other than the approved ones leave nothing behind.
                run(&steps[0][1..], b"{}\nanother lock\n", false);
                run(&steps[0][1..], stdin, found);
                let link = || std::fs::read_link(shown.join("bin/own-zeta")).ok();
                assert_eq!(link(), before, "{layout}: staging replaces nothing");
                if found {
                    run(&steps[1][1..], b"", true);
                    before = link();
                    // A second run of the same version fails without touching the one in use.
                    run(&steps[0][1..], stdin, false);
                    // A refused switch takes its staged version with it, never the live one.
                    run(&steps[2][1..], b"", true);
                    let refused = plugin.steps("refused");
                    run(&refused[0][1..], stdin, true);
                    run(&refused[2][1..], b"", true);
                }
            }
            if !found {
                continue;
            }
            assert_eq!(image_copy(), untouched, "{layout}: the image's copy stays");
            let find = ["-c", "command -v own-zeta; own-zeta"].map(str::to_string);
            let ran = run(&find, b"", true);
            let (binary, output) = ran.split_once('\n').unwrap();
            assert_eq!(output, "ran\n", "{layout}");
            assert_eq!(
                cwd.join(binary).canonicalize().unwrap(),
                shown.join("bin/own-zeta").canonicalize().unwrap(),
                "{layout}"
            );
            let versions = shown.join("lib/aoe-plugin-adapters/acme.zeta/zeta");
            assert_eq!(std::fs::read_dir(&versions).unwrap().count(), 1, "{layout}");
            let dir = versions.join("v2");
            let file = |name| std::fs::read_to_string(dir.join(name)).unwrap();
            assert_eq!(
                file("package.json"),
                format!("{package_json}\n"),
                "{layout}"
            );
            assert_eq!(file("package-lock.json"), "the lock\n", "{layout}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn lock_and_installed_manifest_disagree_keeps_published_connector() {
        use serde_json::json;
        use std::io::{Seek, Write};
        use std::os::unix::fs::{symlink, PermissionsExt};
        let mismatch = json!({"bin":{"zeta":"other.js"}});
        let escape = json!({"bin":{"zeta":"redirect/../cli.js"}});
        for (case, name, binary, patch, target, accepted) in [
            ("bin disagreement", "pkg", "zeta", mismatch, "file", false),
            (
                "wrong name",
                "pkg",
                "zeta",
                json!({"name":"other"}),
                "file",
                false,
            ),
            (
                "wrong version",
                "pkg",
                "zeta",
                json!({"version":"2.0.0"}),
                "file",
                false,
            ),
            (
                "nonmatching string bin",
                "pkg",
                "zeta",
                json!({"bin":"cli.js"}),
                "file",
                false,
            ),
            (
                "missing bin",
                "pkg",
                "zeta",
                json!({"bin":null}),
                "file",
                false,
            ),
            ("missing target", "pkg", "zeta", json!({}), "missing", false),
            ("escaping target", "pkg", "zeta", json!({}), "escape", false),
            (
                "symlink parent escape",
                "pkg",
                "zeta",
                escape,
                "symlink parent",
                false,
            ),
            (
                "directory target",
                "pkg",
                "zeta",
                json!({}),
                "directory",
                false,
            ),
            (
                "scoped object bin",
                "@acme/pkg",
                "zeta",
                json!({}),
                "file",
                true,
            ),
            ("leading hyphen", "-pkg", "zeta", json!({}), "file", true),
            (
                "unscoped string bin",
                "pkg",
                "pkg",
                json!({"bin":"cli.js"}),
                "file",
                true,
            ),
            (
                "scoped string bin",
                "@acme/pkg",
                "pkg",
                json!({"bin":"cli.js"}),
                "file",
                true,
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let prefix = tmp.path().join("prefix");
            let tools = prefix.join("bin");
            link_node(&tools);
            let fixture = tmp.path().join("installed");
            std::fs::create_dir(&fixture).unwrap();
            std::fs::write(
                tools.join("npm"),
                "#!/bin/sh\ncase $1 in prefix) echo \"$TEST_PREFIX\";; ci) mkdir -p \"node_modules/$TEST_PACKAGE\"; cp -R \"$TEST_INSTALLED/.\" \"node_modules/$TEST_PACKAGE/\";; *) exit 1;; esac\n",
            )
            .unwrap();
            std::fs::set_permissions(tools.join("npm"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let path =
                std::env::join_paths([tools.clone(), "/usr/bin".into(), "/bin".into()]).unwrap();
            let lock = json!({"lockfileVersion":3,"packages":{
                "":{"dependencies":{(name):"1.0.0"}},
                (format!("node_modules/{name}")):{"version":"1.0.0","bin":{(binary):"cli.js"}}
            }});
            let plugin = NpmInstall {
                binary: "own-zeta".into(),
                package: format!("{name}@1.0.0"),
                plugin: Some(PluginLock {
                    key: "acme.zeta/zeta".into(),
                    bin: format!("node_modules/{name}/cli.js"),
                    image_binary: binary.into(),
                    dir: Default::default(),
                    stdin: format!("{}\n{lock}\n", json!({"dependencies":{(name):"1.0.0"}}))
                        .into_bytes(),
                }),
            };
            let run = |step: &[String], stdin: &[u8]| {
                let mut input = tempfile::tempfile().unwrap();
                input.write_all(stdin).unwrap();
                input.rewind().unwrap();
                std::process::Command::new("/bin/sh")
                    .args(&step[1..])
                    .env("PATH", &path)
                    .env("TEST_PREFIX", &prefix)
                    .env("TEST_PACKAGE", name)
                    .env("TEST_INSTALLED", &fixture)
                    .current_dir(tmp.path())
                    .stdin(input)
                    .output()
                    .unwrap()
            };
            let mut manifest = json!({"name":name,"version":"1.0.0","bin":{(binary):"cli.js"}});
            std::fs::write(fixture.join("package.json"), manifest.to_string()).unwrap();
            std::fs::write(fixture.join("cli.js"), "#!/bin/sh\necho v1\n").unwrap();
            let stdin = &plugin.plugin.as_ref().unwrap().stdin;
            let initial = plugin.steps("v1");
            for (step, input) in [(&initial[0], stdin.as_slice()), (&initial[1], &b""[..])] {
                let output = run(step, input);
                assert!(
                    output.status.success(),
                    "{case}: initial install: {output:?}"
                );
            }
            let link = tools.join("own-zeta");
            let previous = std::fs::read_link(&link).unwrap();
            manifest
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            manifest
                .as_object_mut()
                .unwrap()
                .retain(|_, value| !value.is_null());
            std::fs::write(fixture.join("package.json"), manifest.to_string()).unwrap();
            std::fs::write(fixture.join("cli.js"), "#!/bin/sh\necho v2\n").unwrap();
            std::fs::write(fixture.join("other.js"), "#!/bin/sh\necho other\n").unwrap();
            if target == "symlink parent" {
                let outside = tmp.path().join("outside");
                std::fs::create_dir_all(outside.join("nested")).unwrap();
                std::fs::write(outside.join("cli.js"), "#!/bin/sh\necho outside\n").unwrap();
                symlink(outside.join("nested"), fixture.join("redirect")).unwrap();
            } else if target != "file" {
                std::fs::remove_file(fixture.join("cli.js")).unwrap();
                match target {
                    "escape" => {
                        let outside = tmp.path().join("outside");
                        std::fs::write(&outside, "#!/bin/sh\necho outside\n").unwrap();
                        symlink(outside, fixture.join("cli.js")).unwrap();
                    }
                    "directory" => std::fs::create_dir(fixture.join("cli.js")).unwrap(),
                    "missing" => {}
                    _ => unreachable!(),
                }
            }
            let steps = plugin.steps("v2");
            let output = run(&steps[0], stdin);
            assert_eq!(output.status.success(), accepted, "{case}: {output:?}");
            assert_eq!(
                std::fs::read_link(&link).unwrap(),
                previous,
                "{case}: staging switched PATH"
            );
            if accepted {
                let output = run(&steps[1], b"");
                assert!(output.status.success(), "{case}: {output:?}");
            } else {
                assert!(
                    !prefix
                        .join("lib/aoe-plugin-adapters/acme.zeta/zeta/v2")
                        .exists(),
                    "{case}: refused version survived"
                );
            }
            let output = std::process::Command::new(&link).output().unwrap();
            assert!(output.status.success(), "{case}: {output:?}");
            let expected: &[u8] = if accepted { b"v2\n" } else { b"v1\n" };
            assert_eq!(output.stdout, expected, "{case}");
        }
    }

    /// A connector that keeps running through a reinstall still finds its files; a later install
    /// removes them once it has stopped.
    #[cfg(unix)]
    #[test]
    fn a_reinstall_keeps_the_version_a_connector_runs_from() {
        use std::io::{BufRead, Write};
        let tmp = tempfile::tempdir().unwrap();
        // The prefix and the agent id may repeat the names the layout uses.
        let root = tmp.path().join("node_modules/prefix");
        let versions = root.join("lib/aoe-plugin-adapters/acme.zeta/aoe-plugin-adapters");
        let bin = "node_modules/pkg/cli.js";
        let plugin = NpmInstall {
            binary: "own-zeta".to_string(),
            package: "pkg@1.0.0".to_string(),
            plugin: Some(PluginLock {
                key: "acme.zeta/aoe-plugin-adapters".to_string(),
                bin: bin.to_string(),
                image_binary: "zeta".to_string(),
                dir: Default::default(),
                stdin: Vec::new(),
            }),
        };
        let write = |path: &std::path::Path, script: String| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let npm = format!("#!/bin/sh\necho '{}'\n", root.display());
        write(&root.join("bin/npm"), npm);
        let sh = |args: &[&str]| {
            let mut command = std::process::Command::new("/bin/sh");
            let path = format!("{}:/usr/bin:/bin", root.join("bin").display());
            command.args(args).env("PATH", path);
            command
        };
        let publish = |version: &str| {
            let script = "#!/bin/sh\necho up\nread -r _\ncat \"${0%/*}/late\"\n";
            write(&versions.join(version).join(bin), script.to_string());
            std::fs::write(
                versions.join(version).join("node_modules/pkg/late"),
                version,
            )
            .unwrap();
            let steps = plugin.steps(version);
            let args: Vec<&str> = steps[1][1..].iter().map(String::as_str).collect();
            let output = sh(&args).output().unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        publish("v1");
        // A package can contain a similarly named marker, but it does not own the version.
        std::fs::write(versions.join("v1/node_modules/pkg/.aoe-root"), b"").unwrap();
        let launch = crate::acp::adapters::CONTAINER_LAUNCH_SCRIPT;
        let mut worker = sh(&["-c", launch, "own-zeta", "zeta"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = std::io::BufReader::new(worker.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        assert_eq!(line, "up\n");

        publish("v2");
        assert!(
            versions.join("v1").is_dir(),
            "the worker still runs from v1"
        );
        // Old enough for every later install to remove, but for the connector.
        let age = || {
            let args = ["-c", r#"touch -t 202001010000 "$0""#];
            let dir = versions.join("v1");
            assert!(sh(&args).arg(dir).status().unwrap().success());
        };
        age();
        publish("v3");
        assert!(!versions.join("v2").exists(), "nothing ran from v2");
        worker.stdin.take().unwrap().write_all(b"\n").unwrap();
        line.clear();
        out.read_line(&mut line).unwrap();
        assert_eq!(line, "v1");
        assert!(worker.wait().unwrap().success());

        age();
        publish("v4");
        assert!(!versions.join("v1").exists(), "the connector stopped");
    }
}
