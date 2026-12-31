//! `aoe service` command implementation: install the Daemon as a login service.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};

use crate::session::config::effective_profile;

const LAUNCHD_LABEL: &str = "com.agentofempires.daemon";
const SYSTEMD_UNIT: &str = "aoe";
const SERVICE_LOG: &str = "service.log";

#[derive(Args)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: ServiceCommands,
}

#[derive(Subcommand)]
pub enum ServiceCommands {
    /// Install and start the Daemon as a login service (launchd on macOS, systemd on Linux)
    Install(InstallArgs),
    /// Stop and remove the Daemon login service
    Uninstall,
    /// Show whether the Daemon login service is installed and running
    Status(StatusArgs),
}

#[derive(Args)]
pub struct InstallArgs {
    /// The aoe executable the service runs [default: this executable]
    #[arg(long, value_name = "PATH")]
    pub binary: Option<PathBuf>,
    /// Write the unit file without loading or starting it
    #[arg(long)]
    pub no_start: bool,
}

#[derive(Args)]
pub struct StatusArgs {
    /// Print the status as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Launchd,
    Systemd,
}

impl Platform {
    fn current() -> Result<Self> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self::Launchd)
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Self::Systemd)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            bail!("aoe service supports macOS and Linux only")
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Launchd => "launchd",
            Self::Systemd => "systemd",
        }
    }
}

/// What the service runs and where it lives, independent of the OS calls that load it.
struct ServiceSpec {
    platform: Platform,
    profile: String,
    default_profile: String,
    binary: PathBuf,
    home: PathBuf,
    app_dir: PathBuf,
    path_env: Option<String>,
}

impl ServiceSpec {
    fn label(&self) -> String {
        launchd_label(&self.profile, &self.default_profile)
    }

    fn unit_name(&self) -> String {
        systemd_unit_name(&self.profile, &self.default_profile)
    }

    fn unit_path(&self) -> PathBuf {
        match self.platform {
            Platform::Launchd => self
                .home
                .join("Library/LaunchAgents")
                .join(format!("{}.plist", self.label())),
            Platform::Systemd => self.systemd_config_dir().join(self.unit_name()),
        }
    }

    fn systemd_config_dir(&self) -> PathBuf {
        self.home.join(".config/systemd/user")
    }

    fn program_args(&self) -> Vec<String> {
        program_args(&self.binary, &self.profile, &self.default_profile)
    }

    fn log_path(&self) -> PathBuf {
        self.app_dir.join(SERVICE_LOG)
    }

    fn render(&self) -> String {
        match self.platform {
            Platform::Launchd => self.render_launchd(),
            Platform::Systemd => self.render_systemd(),
        }
    }

    fn render_launchd(&self) -> String {
        let mut args = String::new();
        for arg in self.program_args() {
            args.push_str(&format!("    <string>{}</string>\n", xml_escape(&arg)));
        }
        let environment = self
            .path_env
            .as_ref()
            .map(|path| {
                format!(
                    "  <key>EnvironmentVariables</key>\n  <dict>\n    <key>PATH</key>\n    \
                     <string>{}</string>\n  </dict>\n",
                    xml_escape(path)
                )
            })
            .unwrap_or_default();
        let log = xml_escape(&self.log_path().display().to_string());
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \x20 <key>Label</key>\n\
             \x20 <string>{label}</string>\n\
             \x20 <key>ProgramArguments</key>\n\
             \x20 <array>\n\
             {args}\
             \x20 </array>\n\
             \x20 <key>RunAtLoad</key>\n\
             \x20 <true/>\n\
             \x20 <key>KeepAlive</key>\n\
             \x20 <true/>\n\
             \x20 <key>WorkingDirectory</key>\n\
             \x20 <string>{home}</string>\n\
             \x20 <key>StandardOutPath</key>\n\
             \x20 <string>{log}</string>\n\
             \x20 <key>StandardErrorPath</key>\n\
             \x20 <string>{log}</string>\n\
             {environment}\
             </dict>\n\
             </plist>\n",
            label = xml_escape(&self.label()),
            home = xml_escape(&self.home.display().to_string()),
        )
    }

    fn render_systemd(&self) -> String {
        let exec: Vec<String> = self
            .program_args()
            .iter()
            .map(|arg| systemd_quote(arg))
            .collect();
        let environment = self
            .path_env
            .as_ref()
            .map(|path| format!("Environment=\"PATH={}\"\n", systemd_escape_value(path)))
            .unwrap_or_default();
        format!(
            "[Unit]\n\
             Description=Agent of Empires daemon\n\
             After=network-online.target\n\
             Wants=network-online.target\n\
             \n\
             [Service]\n\
             Type=notify\n\
             ExecStart={exec}\n\
             Restart=on-failure\n\
             RestartSec=2\n\
             TimeoutStartSec=120\n\
             TimeoutStopSec=30\n\
             {environment}\
             \n\
             [Install]\n\
             WantedBy=default.target\n",
            exec = exec.join(" "),
        )
    }
}

/// The launchd job label for `profile`. The default profile keeps the label
/// that `launchctl kickstart` advice in AoE errors names.
fn launchd_label(profile: &str, default_profile: &str) -> String {
    if profile == default_profile {
        return LAUNCHD_LABEL.to_string();
    }
    let escaped: String = profile
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("{LAUNCHD_LABEL}.{escaped}")
}

/// The systemd user unit name for `profile`: `aoe.service` for the default,
/// `aoe@<profile>.service` for another profile.
fn systemd_unit_name(profile: &str, default_profile: &str) -> String {
    if profile == default_profile {
        return format!("{SYSTEMD_UNIT}.service");
    }
    format!("{SYSTEMD_UNIT}@{}.service", systemd_escape(profile))
}

fn program_args(binary: &Path, profile: &str, default_profile: &str) -> Vec<String> {
    let mut args = vec![binary.display().to_string()];
    if profile != default_profile {
        args.push("-p".to_string());
        args.push(profile.to_string());
    }
    args.push("serve".to_string());
    args.push("--foreground".to_string());
    args.push("--no-open".to_string());
    args
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// systemd escapes the bytes it cannot put in a unit name. `-` is escaped in an
/// instance name so `aoe@my-app` and `aoe@my\x2dapp` cannot collide.
fn systemd_escape(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            out.push(byte as char);
        } else {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out
}

fn systemd_quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@+,".contains(c));
    if plain {
        return value.to_string();
    }
    format!("\"{}\"", systemd_escape_value(value))
}

/// Escape a value for a double-quoted systemd `Environment=` or `ExecStart=`.
fn systemd_escape_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
}

impl ServiceSpec {
    fn current(profile: &str, binary: Option<PathBuf>) -> Result<Self> {
        let platform = Platform::current()?;
        let binary = match binary {
            Some(path) => path,
            None => std::env::current_exe()
                .context("locating the aoe executable")?
                .canonicalize()
                .context("resolving the aoe executable path")?,
        };
        anyhow::ensure!(
            binary.is_file(),
            "The service executable does not exist: {}",
            binary.display()
        );
        let home = dirs::home_dir().context("Cannot find home directory")?;
        Ok(Self {
            platform,
            profile: effective_profile(profile),
            default_profile: effective_profile(""),
            binary,
            home,
            app_dir: crate::session::get_app_dir()?,
            path_env: std::env::var("PATH").ok().filter(|path| !path.is_empty()),
        })
    }
}

#[tracing::instrument(target = "cli.service", skip_all)]
pub async fn run(profile: &str, command: ServiceCommands) -> Result<()> {
    match command {
        ServiceCommands::Install(args) => install(profile, args),
        ServiceCommands::Uninstall => uninstall(profile),
        ServiceCommands::Status(args) => status(profile, args),
    }
}

fn install(profile: &str, args: InstallArgs) -> Result<()> {
    let spec = ServiceSpec::current(profile, args.binary)?;
    let unit_path = spec.unit_path();
    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::create_dir_all(&spec.app_dir)
        .with_context(|| format!("creating {}", spec.app_dir.display()))?;
    write_unit(&unit_path, spec.render().as_bytes())?;
    println!(
        "Installed the {} service {} at {}",
        spec.platform.name(),
        match spec.platform {
            Platform::Launchd => spec.label(),
            Platform::Systemd => spec.unit_name(),
        },
        unit_path.display()
    );
    if args.no_start {
        println!("Not started (--no-start). Start it with `aoe service install` again or your service manager.");
        return Ok(());
    }
    load(&spec, &unit_path)?;
    println!("Started the aoe daemon as a login service. Check it with `aoe service status`.");
    Ok(())
}

fn uninstall(profile: &str) -> Result<()> {
    let spec = ServiceSpec::current(profile, None)?;
    let unit_path = spec.unit_path();
    if unit_path.exists() {
        stop_and_remove(&spec, &unit_path)?;
        println!(
            "Removed the aoe daemon login service ({})",
            unit_path.display()
        );
    } else {
        println!(
            "No aoe daemon login service is installed ({} is absent)",
            unit_path.display()
        );
    }
    Ok(())
}

fn status(profile: &str, args: StatusArgs) -> Result<()> {
    let spec = ServiceSpec::current(profile, None)?;
    let unit_path = spec.unit_path();
    let installed = unit_path.exists();
    let active = installed && is_active(&spec);
    let name = match spec.platform {
        Platform::Launchd => spec.label(),
        Platform::Systemd => spec.unit_name(),
    };
    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "platform": spec.platform.name(),
                "name": name,
                "unit_path": unit_path.display().to_string(),
                "installed": installed,
                "active": active,
            })
        );
    } else if installed {
        println!("Service: {} ({})", name, unit_path.display());
        println!("State:   {}", if active { "running" } else { "stopped" });
    } else {
        println!("Service: not installed");
    }
    if !installed || !active {
        return Err(super::Exit(1).into());
    }
    Ok(())
}

fn write_unit(path: &Path, contents: &[u8]) -> Result<()> {
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, contents).with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn run_tool(program: &str, args: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("running {program}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!(
            "{program} {} failed: {}",
            args.join(" "),
            if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            }
        );
    }
    Ok(())
}

fn run_tool_best_effort(program: &str, args: &[&str]) {
    let _ = Command::new(program).args(args).output();
}

fn load(spec: &ServiceSpec, unit_path: &Path) -> Result<()> {
    match spec.platform {
        Platform::Launchd => {
            let domain = format!("gui/{}", nix::unistd::getuid().as_raw());
            let target = format!("{domain}/{}", spec.label());
            let path = unit_path.display().to_string();
            let _ = Command::new("launchctl")
                .args(["bootout", &target])
                .output();
            let output = Command::new("launchctl")
                .args(["bootstrap", &domain, &path])
                .output()
                .context("running launchctl bootstrap")?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.contains("already loaded") && !stderr.contains("already bootstrapped") {
                    bail!("launchctl bootstrap failed: {}", stderr.trim());
                }
            }
        }
        Platform::Systemd => {
            run_tool("systemctl", &["--user", "daemon-reload"])?;
            run_tool(
                "systemctl",
                &["--user", "enable", "--now", &spec.unit_name()],
            )?;
        }
    }
    Ok(())
}

fn stop_and_remove(spec: &ServiceSpec, unit_path: &Path) -> Result<()> {
    match spec.platform {
        Platform::Launchd => {
            let domain = format!("gui/{}", nix::unistd::getuid().as_raw());
            let target = format!("{domain}/{}", spec.label());
            run_tool_best_effort("launchctl", &["bootout", &target]);
        }
        Platform::Systemd => {
            run_tool_best_effort(
                "systemctl",
                &["--user", "disable", "--now", &spec.unit_name()],
            );
        }
    }
    std::fs::remove_file(unit_path).with_context(|| format!("removing {}", unit_path.display()))?;
    if spec.platform == Platform::Systemd {
        run_tool_best_effort("systemctl", &["--user", "daemon-reload"]);
    }
    Ok(())
}

fn is_active(spec: &ServiceSpec) -> bool {
    match spec.platform {
        Platform::Launchd => {
            let target = format!("gui/{}/{}", nix::unistd::getuid().as_raw(), spec.label());
            Command::new("launchctl")
                .args(["print", &target])
                .output()
                .is_ok_and(|output| output.status.success())
        }
        Platform::Systemd => Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", &spec.unit_name()])
            .status()
            .is_ok_and(|status| status.success()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(platform: Platform, profile: &str) -> ServiceSpec {
        ServiceSpec {
            platform,
            profile: profile.to_string(),
            default_profile: "main".to_string(),
            binary: PathBuf::from("/Applications/AoE.app/Contents/Resources/aoe"),
            home: PathBuf::from("/Users/ada"),
            app_dir: PathBuf::from("/Users/ada/.agent-of-empires"),
            path_env: Some("/opt/homebrew/bin:/usr/bin:/bin".to_string()),
        }
    }

    #[test]
    fn default_profile_keeps_the_known_service_names() {
        assert_eq!(launchd_label("main", "main"), "com.agentofempires.daemon");
        assert_eq!(systemd_unit_name("main", "main"), "aoe.service");
    }

    #[test]
    fn another_profile_gets_its_own_escaped_service() {
        assert_eq!(
            launchd_label("work box", "main"),
            "com.agentofempires.daemon.work-box"
        );
        assert_eq!(
            systemd_unit_name("my-app", "main"),
            "aoe@my\\x2dapp.service"
        );
        assert_eq!(
            spec(Platform::Systemd, "my-app").program_args(),
            [
                "/Applications/AoE.app/Contents/Resources/aoe",
                "-p",
                "my-app",
                "serve",
                "--foreground",
                "--no-open"
            ]
        );
    }

    #[test]
    fn launchd_plist_runs_serve_in_the_foreground_and_keeps_it_alive() {
        let plist = spec(Platform::Launchd, "main").render();
        assert!(plist.contains("<key>Label</key>\n  <string>com.agentofempires.daemon</string>"));
        assert!(plist.contains("<string>/Applications/AoE.app/Contents/Resources/aoe</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n  <true/>"));
        assert!(plist.contains("<string>--foreground</string>"));
        assert!(
            plist.contains("<key>PATH</key>\n    <string>/opt/homebrew/bin:/usr/bin:/bin</string>")
        );
        assert!(plist.contains("/Users/ada/.agent-of-empires/service.log"));
    }

    #[test]
    fn systemd_unit_notifies_and_restarts_on_failure() {
        let unit = spec(Platform::Systemd, "main").render();
        assert!(unit.contains("[Unit]\nDescription=Agent of Empires daemon"));
        assert!(unit.contains("Type=notify"));
        assert!(unit.contains(
            "ExecStart=/Applications/AoE.app/Contents/Resources/aoe serve --foreground --no-open"
        ));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
        assert!(
            unit.contains("Environment=\"PATH=/opt/homebrew/bin:/usr/bin:/bin\""),
            "unit:\n{unit}"
        );
    }

    #[test]
    fn paths_and_values_are_escaped_for_each_format() {
        assert_eq!(xml_escape("a&b<c>\"'"), "a&amp;b&lt;c&gt;&quot;&apos;");
        assert_eq!(
            systemd_escape_value("100% \"x\"\\y"),
            "100%% \\\"x\\\"\\\\y"
        );
        let mut spec = spec(Platform::Systemd, "main");
        spec.binary = PathBuf::from("/Users/Ad a/aoe");
        spec.path_env = Some("100%".to_string());
        let unit = spec.render();
        assert!(unit.contains("ExecStart=\"/Users/Ad a/aoe\" serve --foreground --no-open"));
        assert!(unit.contains("Environment=\"PATH=100%%\""));
    }

    #[test]
    fn unit_paths_follow_the_platform_layout() {
        assert_eq!(
            spec(Platform::Launchd, "main").unit_path(),
            PathBuf::from("/Users/ada/Library/LaunchAgents/com.agentofempires.daemon.plist")
        );
        assert_eq!(
            spec(Platform::Systemd, "main").unit_path(),
            PathBuf::from("/Users/ada/.config/systemd/user/aoe.service")
        );
    }
}
