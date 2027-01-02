//! Logging configuration, subscriber init, and the process-wide runtime filter controller.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use fs2::FileExt;
use regex::Regex;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Registry;

use crate::session::config::{LoggingConfig, RotationKind};

/// Each pattern keeps capture group 1 (the key) and replaces the value. Quoted values run
/// through backslash escapes to their closing quote.
static REDACTORS: LazyLock<[Regex; 6]> = LazyLock::new(|| {
    [
        r#"(?i)((?:set-)?cookie["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\r\n]+)"#,
        r#"(?i)(authorization["']?\s*[:=]\s*")(?:\\.|[^"\\\r\n])+"#,
        r#"(?i)(authorization["']?\s*[:=]\s*')(?:\\.|[^'\\\r\n])+"#,
        r#"(?i)(authorization["']?\s*[:=]\s*)[^\s"'][^\r\n]*"#,
        r#"(?i)((?:\w*token|passphrase|api[_-]?key|\w*password|\w*secret)["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s&"',;]+)"#,
        r#"()(?i:gh[pousr]_[A-Za-z0-9_]+|github_pat_[A-Za-z0-9_]+)"#,
    ]
    .map(|p| Regex::new(p).expect("static redaction pattern"))
});

static USERINFO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([a-z][a-z0-9+.-]*://)[^/?#\s@]+@").expect("static redaction pattern")
});

pub fn redact(text: &str) -> String {
    let mut redacted = USERINFO.replace_all(text, "${1}[REDACTED]@");
    for re in REDACTORS.iter() {
        if let std::borrow::Cow::Owned(next) = re.replace_all(&redacted, "${1}[REDACTED]") {
            redacted = std::borrow::Cow::Owned(next);
        }
    }
    redacted.into_owned()
}

/// Contexts whose stdout is the UI or discarded force the file sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessContext {
    Tui,
    ServeDaemonChild,
    ServeForeground,
    Runner,
    OneShotCli,
}

pub struct SinkResolution {
    pub target: SubscriberTarget,
    pub warning: Option<String>,
}

pub fn resolve_log_path(cfg: &LoggingConfig, app_dir: &Path) -> PathBuf {
    let p = Path::new(&cfg.file_path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        app_dir.join(p)
    }
}

pub fn resolve_sink(cfg: &LoggingConfig, app_dir: &Path, ctx: ProcessContext) -> SinkResolution {
    use crate::session::config::SinkKind;

    let force_file = matches!(
        ctx,
        ProcessContext::Tui
            | ProcessContext::ServeDaemonChild
            | ProcessContext::Runner
            | ProcessContext::OneShotCli
    );
    let want_stdout = matches!(cfg.output, SinkKind::Stdout);

    if want_stdout && !force_file {
        SinkResolution {
            target: SubscriberTarget::Stdout,
            warning: None,
        }
    } else {
        let warning = if want_stdout && force_file {
            Some(format!(
                "[logging].output = \"stdout\" ignored for {:?} (file required to avoid output corruption)",
                ctx
            ))
        } else {
            None
        };
        SinkResolution {
            target: SubscriberTarget::File(
                resolve_log_path(cfg, app_dir),
                RotationPolicy::from(cfg),
            ),
            warning,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RotationPolicy {
    pub kind: RotationKind,
    pub max_size_bytes: u64,
    pub keep_count: u8,
}

impl From<&LoggingConfig> for RotationPolicy {
    fn from(cfg: &LoggingConfig) -> Self {
        // keep_count = 0 would rotate away the only copy.
        Self {
            kind: cfg.rotation,
            max_size_bytes: cfg.max_size_mib.saturating_mul(1024 * 1024),
            keep_count: cfg.keep_count.max(1),
        }
    }
}

pub const DEFAULT_TARGET_ROOTS: &[&str] = &[
    "agent_of_empires",
    "aoe_core",
    "acp",
    "terminal",
    "auth",
    "process",
    "update",
    "containers",
    "git",
    "migrations",
    "plugin",
    "web",
    // `log` carries filter-swap audit events (`log.runtime`).
    "log",
    "cli",
    "tui",
    "session",
    "tmux",
    "http",
    "serve",
    "server",
    "runtime",
    "voice",
    "hooks",
    "sound",
    "telemetry",
    "smart_rename",
    "events",
    "conversation_summary",
    "shutdown",
    "file_watch",
    "push",
    "task",
    "daemon",
];

pub const KNOWN_SUB_TARGETS: &[&str] = &[
    "acp.protocol",
    "acp.protocol.stderr",
    "acp.protocol.tool_dispatch",
    "acp.supervisor",
    "acp.event_store",
    "acp.runner",
    "plugin.host",
    "terminal.ws",
    "auth.token",
    "auth.middleware",
    "auth.rate_limit",
    "auth.passphrase",
    "auth.passkey",
    "auth.device_code",
    "process.signal",
    "process.tree",
    "process.reap",
    "process.ppid",
    "process.systemd",
    "update.fetch",
    "update.cache",
    "update.parse",
    "containers.image",
    "containers.runtime",
    "git.command",
    "git.worktree",
    "web.client",
    "log.runtime",
    "migrations.v036",
    "migrations.v037",
    "migrations.v038",
    "migrations.v039",
    "migrations.v040",
    "migrations.v041",
    "migrations.v043",
    "migrations.v044",
    "migrations.v045",
    "migrations.v046",
    "migrations.v047",
    "migrations.v048",
    "migrations.v052",
    "migrations.v053",
    "migrations.v058",
    "migrations.v061",
    "server.file_watch",
    "server.lifecycle",
    "server.idle_reap",
    "server.runtime",
    "server.session_service",
    "server.session_store",
    "server.sleep_inhibit",
    "server.maintenance",
    "server.status",
    "server.sessions",
    "runtime.ws",
    "file_watch.service",
    "file_watch.subscriber",
    "push.wake_fired",
    "task.panic",
    "session.status_change",
    "session.create",
    "session.delete",
    "session.trash",
    "session.restart",
    "session.start",
    "session.restore",
    "session.rename",
    "session.sync",
    "voice.session",
    "voice.provider",
    "serve.lifecycle",
    "serve.shutdown",
    "daemon.client",
    "acp.queue",
    "plugin.install",
    "http.api.telemetry",
    "http.api.system",
];

/// Only the filter hot-swaps; sink and rotation settings apply on restart.
pub fn apply_persisted_config(
    default_level: &str,
    targets: &std::collections::BTreeMap<String, String>,
    app_dir: &std::path::Path,
) {
    let Some(filter) = build_filter_from_config(default_level, targets) else {
        return;
    };
    match set_filter(&filter) {
        Ok(swap) => {
            // Persisting an unchanged directive would re-fire every runner's watcher.
            if swap.changed {
                tracing::info!(
                    target: "log.runtime",
                    previous = %swap.previous,
                    current = %swap.current,
                    source = "settings",
                    "filter swapped"
                );
                persist_runtime_filter(&swap.current, app_dir);
            }
        }
        Err(LogFilterError::Unavailable) => {
            persist_runtime_filter(&filter, app_dir);
        }
        Err(e) => {
            tracing::warn!(
                target: "log.runtime",
                error = %e,
                filter = %filter,
                "settings-driven filter swap failed"
            );
        }
    }
}

/// Overrides follow the roots because EnvFilter is last-wins per target.
pub fn build_filter_from_config(
    default_level: &str,
    targets: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let baseline_level = LogLevel::parse(default_level)?;
    let mut s = LogConfig::filter_for_level(baseline_level);
    for (target, lvl) in targets {
        if target.is_empty() {
            continue;
        }
        if LogLevel::parse(lvl).is_none() {
            continue;
        }
        s.push(',');
        s.push_str(target);
        s.push('=');
        s.push_str(lvl);
    }
    Some(s)
}

pub fn load_persisted_filter() -> Option<String> {
    let config = crate::session::load_config().ok().flatten()?;
    build_filter_from_config(&config.logging.default_level, &config.logging.targets)
}

pub fn serve_default_filter() -> String {
    LogConfig::serve_default()
        .filter_string()
        .expect("serve_default sets a level")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "trace" => Some(Self::Trace),
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogConfig {
    pub level: Option<LogLevel>,
    pub acp_trace: bool,
    pub terminal_trace: bool,
}

impl LogConfig {
    pub fn from_env() -> Self {
        let level = std::env::var("AOE_LOG_LEVEL")
            .ok()
            .and_then(|v| LogLevel::parse(&v))
            .or_else(|| {
                if std::env::var("AGENT_OF_EMPIRES_DEBUG").is_ok() {
                    Some(LogLevel::Debug)
                } else {
                    None
                }
            });
        Self {
            level,
            acp_trace: std::env::var("AOE_ACP_TRACE").is_ok(),
            terminal_trace: std::env::var("AOE_TERMINAL_TRACE").is_ok(),
        }
    }

    pub fn serve_default() -> Self {
        Self {
            level: Some(LogLevel::Info),
            acp_trace: false,
            terminal_trace: false,
        }
    }

    pub fn filter_string(&self) -> Option<String> {
        let level = self.level?;
        let mut s = Self::filter_for_level(level);
        if self.acp_trace {
            s.push_str(
                ",agent_client_protocol=debug,agent_client_protocol::jsonrpc::transport_actor=trace",
            );
        }
        if self.terminal_trace {
            s.push_str(",terminal=trace");
        }
        Some(s)
    }

    /// The `warn` catch-all keeps dependency crates to warn/error at any level.
    pub fn filter_for_level(level: LogLevel) -> String {
        let lvl = level.as_str();
        let mut s = String::from("warn");
        for t in DEFAULT_TARGET_ROOTS {
            s.push_str(&format!(",{t}={lvl}"));
        }
        s
    }
}

pub enum SubscriberTarget {
    File(PathBuf, RotationPolicy),
    Stdout,
}

pub struct InitResult {
    pub controller: Option<Arc<FilterController>>,
    pub warning: Option<String>,
}

pub struct FilterController {
    inner: reload::Handle<EnvFilter, Registry>,
    current: Mutex<String>,
}

impl FilterController {
    pub fn current(&self) -> String {
        self.current.lock().unwrap().clone()
    }

    pub fn set_filter(&self, directive: &str) -> Result<SwapResult, LogFilterError> {
        let directive = directive.trim();
        if directive.is_empty() {
            return Err(LogFilterError::Invalid("empty filter".into()));
        }
        // Bare global levels would enable debug for hyper/rustls/tower.
        if LogLevel::parse(directive).is_some() {
            return Err(LogFilterError::BareGlobalLevel);
        }
        let filter = EnvFilter::builder()
            .with_regex(false)
            .parse(directive)
            .map_err(|e| LogFilterError::Invalid(e.to_string()))?;
        self.swap(filter, directive.to_string())
    }

    pub fn set_level(&self, level: LogLevel) -> Result<SwapResult, LogFilterError> {
        let directive = LogConfig::filter_for_level(level);
        let filter = EnvFilter::builder()
            .with_regex(false)
            .parse(&directive)
            .map_err(|e| LogFilterError::Invalid(e.to_string()))?;
        self.swap(filter, directive)
    }

    fn swap(&self, filter: EnvFilter, directive: String) -> Result<SwapResult, LogFilterError> {
        let mut current = self.current.lock().unwrap();
        let previous = current.clone();
        // A logged no-op swap lands in the watched dir and re-triggers the watcher.
        if previous == directive {
            return Ok(SwapResult {
                previous,
                current: directive,
                changed: false,
            });
        }
        self.inner
            .modify(|f| *f = filter)
            .map_err(|e| LogFilterError::Invalid(e.to_string()))?;
        *current = directive.clone();
        Ok(SwapResult {
            previous,
            current: directive,
            changed: true,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SwapResult {
    pub previous: String,
    pub current: String,
    pub changed: bool,
}

#[derive(Debug)]
pub enum LogFilterError {
    Invalid(String),
    BareGlobalLevel,
    Unavailable,
}

impl std::fmt::Display for LogFilterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(msg) => write!(f, "invalid filter: {msg}"),
            Self::BareGlobalLevel => write!(
                f,
                "bare global level not accepted in filter mode; use set_level instead"
            ),
            Self::Unavailable => write!(f, "log subscriber not initialized in reloadable mode"),
        }
    }
}

impl std::error::Error for LogFilterError {}

pub type TeeLayer = crate::acp::session_tee::SessionTeeLayer;

pub fn init_subscriber(target: SubscriberTarget, filter: String) -> InitResult {
    init_subscriber_with_options(target, filter, false, None, true)
}

/// Silences the debug lines every start logs, which one-shot commands would
/// otherwise bury the shared `debug.log` under.
pub const HIDE_START_LINES: &str =
    ",aoe_core::migrations::version=off,session.config.resolves=off,update.cache.hit=off";

pub fn log_started() {
    tracing::info!(
        target: "log.runtime",
        version = env!("CARGO_PKG_VERSION"),
        pid = std::process::id(),
        "aoe started"
    );
}

/// Default Full output without the span chain prefix. The enclosing
/// `acp_session` label is added unless the event declares its own `session`.
pub struct NoSpanFormat;

impl<S, N> tracing_subscriber::fmt::FormatEvent<S, N> for NoSpanFormat
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> tracing_subscriber::fmt::FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let meta = event.metadata();
        write!(
            writer,
            "{}  {} {}: ",
            crate::time::Timestamp::now().to_rfc3339_opts(crate::time::SecondsFormat::Micros, true),
            meta.level(),
            meta.target(),
        )?;
        if meta.fields().field("session").is_none() {
            if let Some(session) = acp_session_label(ctx) {
                write!(writer, "session={session} ")?;
            }
        }
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// The `session` field of the enclosing `acp_session` span, which the span
/// chain would otherwise carry.
fn acp_session_label<S, N>(ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>) -> Option<String>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> tracing_subscriber::fmt::FormatFields<'a> + 'static,
{
    let span = ctx
        .event_scope()?
        .find(|span| span.name() == "acp_session")?;
    let extensions = span.extensions();
    let fields = extensions
        .get::<tracing_subscriber::fmt::FormattedFields<N>>()?
        .fields
        .as_str();
    let start = if fields.starts_with("session=") {
        0
    } else {
        fields.find(" session=")? + 1
    };
    let value = fields[start + "session=".len()..].split(' ').next()?;
    (!value.is_empty()).then(|| value.to_string())
}

/// `start_marker` writes the filter-immune `[AOE_START_MARKER]` line that
/// delimits daemon and TUI runs; one-shot CLI commands skip it so the last
/// marker in the shared file stays the daemon's.
pub fn init_subscriber_with_options(
    target: SubscriberTarget,
    filter: String,
    show_spans: bool,
    session_tee: Option<TeeLayer>,
    start_marker: bool,
) -> InitResult {
    let parsed = match EnvFilter::builder().with_regex(false).parse(&filter) {
        Ok(f) => f,
        Err(e) => {
            return InitResult {
                controller: None,
                warning: Some(format!("invalid initial filter {filter:?}: {e}")),
            };
        }
    };
    let (reload_layer, handle) = reload::Layer::new(parsed);
    let sink = match &target {
        SubscriberTarget::File(path, _) => ActiveSink::File(path.clone()),
        SubscriberTarget::Stdout => ActiveSink::Stdout,
    };

    // Only the JSON formatter can drop spans, so a custom FormatEvent does it here.
    let install_result = match target {
        SubscriberTarget::File(path, policy) => match SizeRotatingWriter::new(path.clone(), policy)
        {
            Ok(mut writer) => {
                if start_marker {
                    write_raw_startup_marker(&mut writer);
                }
                let mw = std::sync::Mutex::new(writer);
                if show_spans {
                    let fmt_layer = tracing_subscriber::fmt::layer()
                        .with_writer(mw)
                        .with_ansi(false);
                    Registry::default()
                        .with(reload_layer)
                        .with(fmt_layer)
                        .with(session_tee)
                        .try_init()
                        .map_err(|e| e.to_string())
                } else {
                    let fmt_layer = tracing_subscriber::fmt::layer()
                        .with_writer(mw)
                        .with_ansi(false)
                        .event_format(NoSpanFormat);
                    Registry::default()
                        .with(reload_layer)
                        .with(fmt_layer)
                        .with(session_tee)
                        .try_init()
                        .map_err(|e| e.to_string())
                }
            }
            Err(e) => Err(format!("open log file {}: {e}", path.display())),
        },
        SubscriberTarget::Stdout => {
            if start_marker {
                write_raw_startup_marker(&mut std::io::stdout());
            }
            if show_spans {
                let fmt_layer = tracing_subscriber::fmt::layer().with_ansi(false);
                Registry::default()
                    .with(reload_layer)
                    .with(fmt_layer)
                    .with(session_tee)
                    .try_init()
                    .map_err(|e| e.to_string())
            } else {
                let fmt_layer = tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .event_format(NoSpanFormat);
                Registry::default()
                    .with(reload_layer)
                    .with(fmt_layer)
                    .with(session_tee)
                    .try_init()
                    .map_err(|e| e.to_string())
            }
        }
    };

    match install_result {
        Ok(()) => {
            _ = ACTIVE_SINK.set(sink);
            let controller = Arc::new(FilterController {
                inner: handle,
                current: Mutex::new(filter),
            });
            InitResult {
                controller: Some(controller),
                warning: None,
            }
        }
        Err(msg) => InitResult {
            controller: None,
            warning: Some(msg),
        },
    }
}

fn write_raw_startup_marker(writer: &mut dyn Write) {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let pid = std::process::id();
    let birth = crate::process::process_birth_identity(pid).ok().flatten();
    let (boot_id, start_id) = birth
        .as_ref()
        .map_or(("unavailable", "unavailable"), |birth| {
            (birth.boot_id.as_str(), birth.start_id.as_str())
        });
    let line = format!(
        "{} INFO log.runtime [AOE_START_MARKER] version={} pid={pid} boot_id={boot_id} start_id={start_id} exe={exe}\n",
        crate::time::Timestamp::now().to_rfc3339(),
        env!("CARGO_PKG_VERSION"),
    );
    _ = writer.write_all(line.as_bytes());
    _ = writer.flush();
}

/// Size-based rotating writer safe across processes. Buffers to `\n` so rotation never
/// splits an event, detects another process's rotation by inode, and rotates under an
/// `fs2` lock on `{path}.lock`, which stays on disk.
pub struct SizeRotatingWriter {
    path: PathBuf,
    file: std::fs::File,
    policy: RotationPolicy,
    fd_inode: u64,
    line_buf: Vec<u8>,
    /// Accepted bytes that are not in the file yet: the rotation lock was held or a write failed.
    held: Vec<u8>,
    dropped_lines: usize,
    lock_stuck: bool,
    unsynced_archive: Option<std::fs::File>,
}

const MAX_BUFFERED_LINE: usize = 8 * 1024;
const MAX_HELD_BYTES: usize = 1024 * 1024;
const ROTATION_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

enum Rotation {
    Settled,
    /// Another writer still holds the lock, so the full file must not grow.
    Busy,
}

impl SizeRotatingWriter {
    pub fn new(path: PathBuf, policy: RotationPolicy) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let (file, fd_inode) = Self::open_and_stat(&path)?;
        let mut writer = Self {
            path,
            file,
            policy,
            fd_inode,
            line_buf: Vec::with_capacity(1024),
            held: Vec::new(),
            dropped_lines: 0,
            lock_stuck: false,
            unsynced_archive: None,
        };
        writer.lock_stuck = matches!(writer.check_rotation(), Ok(Rotation::Busy));
        Ok(writer)
    }

    fn open_and_stat(path: &Path) -> std::io::Result<(std::fs::File, u64)> {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let meta = file.metadata()?;
        Ok((file, file_inode(&meta)))
    }

    fn emit_line(&mut self, line: &[u8]) -> std::io::Result<()> {
        let (outcome, started) = match self.replay_held() {
            Ok(Rotation::Settled) => self.append_keeping_rest(line),
            unsettled => (unsettled, false),
        };
        if !started {
            self.hold(line);
        }
        outcome.map(|_| ())
    }

    fn hold(&mut self, line: &[u8]) {
        if line.is_empty() {
            return;
        }
        if self.dropped_lines == 0 && self.held.len() + line.len() <= MAX_HELD_BYTES {
            self.held.extend_from_slice(line);
        } else {
            self.dropped_lines += 1;
        }
    }

    fn replay_held(&mut self) -> std::io::Result<Rotation> {
        let mut held = std::mem::take(&mut self.held);
        let mut replayed = 0;
        for line in held.split_inclusive(|&b| b == b'\n') {
            let mut unwritten = line;
            let outcome = self.append(&mut unwritten);
            replayed += line.len() - unwritten.len();
            if !matches!(outcome, Ok(Rotation::Settled)) {
                held.drain(..replayed);
                self.held = held;
                return outcome;
            }
        }
        if self.dropped_lines == 0 {
            return Ok(Rotation::Settled);
        }
        let notice = format!(
            "{} log lines dropped while the log could not be written\n",
            self.dropped_lines
        );
        let (outcome, started) = self.append_keeping_rest(notice.as_bytes());
        if started {
            self.dropped_lines = 0;
        }
        outcome
    }

    /// For use when nothing is held. Also says whether any of `line` reached the file; its
    /// rest is then kept whatever its size, because the file needs the end of that line.
    fn append_keeping_rest(&mut self, line: &[u8]) -> (std::io::Result<Rotation>, bool) {
        let mut unwritten = line;
        let outcome = self.append(&mut unwritten);
        let started = unwritten.len() < line.len();
        if started {
            self.held = unwritten.to_vec();
        }
        (outcome, started)
    }

    /// Leaves in `line` the bytes that did not reach the file.
    fn append(&mut self, line: &mut &[u8]) -> std::io::Result<Rotation> {
        if line.is_empty() {
            return Ok(Rotation::Settled);
        }
        let rotation = self.check_rotation().unwrap_or(Rotation::Settled);
        self.lock_stuck = matches!(rotation, Rotation::Busy);
        if self.lock_stuck {
            return Ok(rotation);
        }
        let written = write_advancing(&mut self.file, line);
        // Sync last: during a slow sync another process can rotate the file just opened.
        if let Some(archive) = self.unsynced_archive.take() {
            _ = archive.sync_all();
        }
        written.map(|()| rotation)
    }

    fn check_rotation(&mut self) -> std::io::Result<Rotation> {
        if matches!(self.policy.kind, RotationKind::Never) {
            return Ok(Rotation::Settled);
        }
        if self.reopen_if_replaced()? >= self.policy.max_size_bytes {
            return self.try_rotate();
        }
        Ok(Rotation::Settled)
    }

    /// Returns the size of the file now at the path.
    fn reopen_if_replaced(&mut self) -> std::io::Result<u64> {
        match std::fs::metadata(&self.path) {
            Ok(meta) if file_inode(&meta) == self.fd_inode => Ok(meta.len()),
            _ => {
                (self.file, self.fd_inode) = Self::open_and_stat(&self.path)?;
                Ok(self.file.metadata()?.len())
            }
        }
    }

    fn try_rotate(&mut self) -> std::io::Result<Rotation> {
        let lock_path = path_with_suffix(&self.path, ".lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        // A suspended process can hold this lock for good, so only the first line waits for it.
        let wait = if self.lock_stuck {
            std::time::Duration::ZERO
        } else {
            ROTATION_WAIT
        };
        if !lock_within(&lock_file, wait)? {
            return Ok(Rotation::Busy);
        }

        // Re-stat under the lock: another process may have rotated since the caller's check.
        if self.reopen_if_replaced()? >= self.policy.max_size_bytes {
            let keep = self.policy.keep_count.max(1);
            // A blocked archive must not prevent rotation of the active log.
            for i in (1..keep).rev() {
                let src = path_with_suffix(&self.path, &format!(".{i}"));
                let dst = path_with_suffix(&self.path, &format!(".{}", i + 1));
                _ = std::fs::rename(&src, &dst);
            }
            let dst = path_with_suffix(&self.path, ".1");
            std::fs::rename(&self.path, &dst)?;
            // Sweep indices above keep_count left behind when the user lowered it.
            let mut misses = 0;
            let mut i = u32::from(keep) + 1;
            while misses < 2 {
                let p = path_with_suffix(&self.path, &format!(".{i}"));
                if p.exists() {
                    _ = std::fs::remove_file(&p);
                    misses = 0;
                } else {
                    misses += 1;
                }
                i += 1;
            }
            let (file, ino) = Self::open_and_stat(&self.path)?;
            self.unsynced_archive = Some(std::mem::replace(&mut self.file, file));
            self.fd_inode = ino;
        }
        // Removing the lockfile would race another process about to lock it.
        Ok(Rotation::Settled)
    }
}

fn lock_within(file: &std::fs::File, wait: std::time::Duration) -> std::io::Result<bool> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(true),
            Err(error) if error.kind() != std::io::ErrorKind::WouldBlock => return Err(error),
            Err(_) if std::time::Instant::now() >= deadline => return Ok(false),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for SizeRotatingWriter {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.file.as_fd()
    }
}

fn write_advancing(file: &mut std::fs::File, bytes: &mut &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        match file.write(bytes) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(written) => *bytes = &bytes[written..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// A failed write keeps its bytes for the next one, so only `flush` reports the failure.
impl Write for SizeRotatingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut consumed = 0;
        while consumed < buf.len() {
            let rest = &buf[consumed..];
            match rest.iter().position(|&b| b == b'\n') {
                Some(idx) => {
                    self.line_buf.extend_from_slice(&rest[..=idx]);
                    consumed += idx + 1;
                    let line = std::mem::take(&mut self.line_buf);
                    _ = self.emit_line(&line);
                }
                None => {
                    self.line_buf.extend_from_slice(rest);
                    consumed = buf.len();
                    if self.line_buf.len() >= MAX_BUFFERED_LINE {
                        let line = std::mem::take(&mut self.line_buf);
                        _ = self.emit_line(&line);
                    }
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let line = std::mem::take(&mut self.line_buf);
        self.emit_line(&line)?;
        self.file.flush()
    }
}

impl Drop for SizeRotatingWriter {
    fn drop(&mut self) {
        _ = self.flush();
    }
}

pub(crate) fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

#[cfg(unix)]
fn file_inode(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}
#[cfg(windows)]
fn file_inode(meta: &std::fs::Metadata) -> u64 {
    use std::os::windows::fs::MetadataExt;
    meta.file_index().unwrap_or(0)
}
#[cfg(not(any(unix, windows)))]
fn file_inode(_meta: &std::fs::Metadata) -> u64 {
    0
}

static CONTROLLER: Mutex<Option<Arc<FilterController>>> = Mutex::new(None);

/// The sink a successful `init_subscriber_with_options` installed in this process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveSink {
    File(PathBuf),
    Stdout,
}

static ACTIVE_SINK: OnceLock<ActiveSink> = OnceLock::new();

/// `None` when no subscriber was installed, including after a failed initialization.
pub fn active_sink() -> Option<ActiveSink> {
    ACTIVE_SINK.get().cloned()
}

pub fn install_controller(c: Arc<FilterController>) {
    *CONTROLLER.lock().unwrap() = Some(c);
}

pub fn controller() -> Option<Arc<FilterController>> {
    CONTROLLER.lock().unwrap().clone()
}

pub fn current_filter() -> Option<String> {
    controller().map(|c| c.current())
}

pub fn set_filter(directive: &str) -> Result<SwapResult, LogFilterError> {
    controller()
        .ok_or(LogFilterError::Unavailable)?
        .set_filter(directive)
}

pub fn set_level(level: LogLevel) -> Result<SwapResult, LogFilterError> {
    controller()
        .ok_or(LogFilterError::Unavailable)?
        .set_level(level)
}

pub fn runtime_filter_path(app_dir: &std::path::Path) -> std::path::PathBuf {
    app_dir.join("runtime_filter")
}

pub fn persist_runtime_filter(directive: &str, app_dir: &std::path::Path) {
    if let Err(e) = std::fs::create_dir_all(app_dir) {
        tracing::warn!(target: "log.runtime", error = %e, "could not create app dir for runtime_filter");
        return;
    }
    let path = runtime_filter_path(app_dir);
    let tmp = app_dir.join("runtime_filter.tmp");
    if let Err(e) = std::fs::write(&tmp, directive) {
        tracing::warn!(target: "log.runtime", error = %e, "could not write runtime_filter.tmp");
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)) {
            tracing::warn!(target: "log.runtime", error = %e, "could not restrict runtime_filter.tmp permissions");
            return;
        }
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        tracing::warn!(target: "log.runtime", error = %e, "could not rename runtime_filter");
    }
}

pub async fn watch_runtime_filter(
    svc: std::sync::Arc<crate::file_watch::FileWatchService>,
    app_dir: std::path::PathBuf,
) {
    use crate::file_watch::{FileMatcher, WatchSpec};

    let target = runtime_filter_path(&app_dir);
    let result = svc.subscribe_channel(
        WatchSpec {
            dir: app_dir.clone(),
            matcher: FileMatcher::Exact(target.clone()),
            debounce: None,
        },
        4,
    );
    let (mut rx, _handle) = match result {
        Ok(pair) => pair,
        Err(e) => {
            tracing::warn!(
                target: "log.runtime",
                error = %e,
                dir = %app_dir.display(),
                "notify watch failed; live propagation disabled"
            );
            return;
        }
    };

    apply_filter_file(&target);

    while rx.recv().await.is_some() {
        apply_filter_file(&target);
    }
}

/// Applies `runtime_filter` when its mtime changes; for processes that poll
/// instead of holding a file watcher.
pub struct RuntimeFilterPoll {
    path: PathBuf,
    last_mtime: Option<std::time::SystemTime>,
}

impl RuntimeFilterPoll {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_mtime: None,
        }
    }

    fn changed(&mut self) -> bool {
        let Ok(mtime) = std::fs::metadata(&self.path).and_then(|m| m.modified()) else {
            return false;
        };
        let changed = self.last_mtime != Some(mtime);
        self.last_mtime = Some(mtime);
        changed
    }

    pub fn apply_if_changed(&mut self) {
        if self.changed() {
            apply_filter_file(&self.path);
        }
    }
}

/// Crate targets a filter may name besides aoe's own roots.
const EXTERNAL_TARGET_ROOTS: &[&str] = &["agent_client_protocol"];

/// Directive roots outside aoe's targets, such as one renamed since the filter
/// was saved, whose directives then match no aoe log (#4991).
fn unknown_target_roots(directive: &str) -> Vec<&str> {
    directive
        .split(',')
        .filter_map(|d| {
            let d = d.trim();
            // A bare target means `target=trace`; a bare level names no target.
            if d.is_empty() || LogLevel::parse(d).is_some() {
                return None;
            }
            let root = d.split(['.', ':', '[', '=']).next()?.trim();
            (!root.is_empty()
                && !DEFAULT_TARGET_ROOTS.contains(&root)
                && !EXTERNAL_TARGET_ROOTS.contains(&root))
            .then_some(root)
        })
        .collect()
}

fn apply_filter_file(path: &std::path::Path) {
    let directive = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return,
    };
    let directive = directive.trim();
    if directive.is_empty() {
        return;
    }
    let unknown = unknown_target_roots(directive);
    if !unknown.is_empty() {
        tracing::warn!(
            target: "log.runtime",
            roots = ?unknown,
            "runtime filter names log targets outside aoe; a renamed aoe target there matches nothing"
        );
    }
    match set_filter(directive) {
        // Logging here would write into the watched dir and re-trigger the watcher.
        Ok(swap) if swap.changed => tracing::info!(
            target: "log.runtime",
            previous = %swap.previous,
            current = %swap.current,
            source = "file-watch",
            "filter swapped"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            target: "log.runtime",
            error = %e,
            directive = %directive,
            "filter swap failed"
        ),
    }
    #[cfg(debug_assertions)]
    if path.with_extension("observe").exists() {
        std::fs::write(path.with_extension("applied"), directive)
            .expect("publish e2e filter application");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeSet;

    /// Every explicit tracing target in AoE and its Daemon client.
    fn source_targets() -> Vec<(PathBuf, String)> {
        fn walk(dir: &Path, pattern: &regex::Regex, out: &mut Vec<(PathBuf, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, pattern, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let src = std::fs::read_to_string(&path).unwrap();
                    for captures in pattern.captures_iter(&src) {
                        let target = captures.get(1).or(captures.get(2)).unwrap().as_str();
                        if !target.starts_with("aoe_test_") {
                            out.push((path.clone(), target.to_string()));
                        }
                    }
                }
            }
        }
        // The trailing comma excludes struct fields such as `target: "codex".to_string()`.
        let pattern = regex::Regex::new(
            r#"target: "([A-Za-z_][A-Za-z0-9_.]*)"\s*,|target = "([A-Za-z_][A-Za-z0-9_.]*)""#,
        )
        .unwrap();
        let mut out = Vec::new();
        let workspace = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
        for source in ["src", "aoe-daemon-client/src"] {
            walk(&workspace.join(source), &pattern, &mut out);
        }
        out
    }

    #[test]
    fn every_source_target_root_is_filtered_and_known_sub_targets_exist() {
        let targets = source_targets();
        assert!(!targets.is_empty(), "the source scan found no targets");
        let unlisted: Vec<String> = targets
            .iter()
            .filter(|(_, target)| {
                let root = target.split('.').next().unwrap();
                !DEFAULT_TARGET_ROOTS.contains(&root) && !EXTERNAL_TARGET_ROOTS.contains(&root)
            })
            .map(|(file, target)| format!("{}: {target}", file.display()))
            .collect();
        assert!(
            unlisted.is_empty(),
            "targets whose root is missing from DEFAULT_TARGET_ROOTS (their events are dropped at every level):\n{}",
            unlisted.join("\n")
        );
        let used: BTreeSet<&str> = targets.iter().map(|(_, t)| t.as_str()).collect();
        let unused: Vec<&str> = KNOWN_SUB_TARGETS
            .iter()
            .copied()
            .filter(|t| !used.contains(t))
            .collect();
        assert!(
            unused.is_empty(),
            "KNOWN_SUB_TARGETS entries no longer used in source: {unused:?}"
        );
    }

    #[test]
    fn rotation_writer_startup_rotates_and_sweeps_past_keep_count() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("debug.log");
        for n in 1..=5 {
            std::fs::write(path.with_extension(format!("log.{n}")), b"old").unwrap();
        }
        std::fs::write(&path, vec![b'x'; 200]).unwrap();
        let policy = RotationPolicy {
            kind: RotationKind::Size,
            max_size_bytes: 64,
            keep_count: 2,
        };
        let _w = SizeRotatingWriter::new(path.clone(), policy).unwrap();
        for n in 1..=5 {
            assert_eq!(
                path.with_extension(format!("log.{n}")).exists(),
                n <= 2,
                ".{n} with keep_count=2"
            );
        }
    }

    #[test]
    fn blocked_older_archive_does_not_prevent_rotating_active_log() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("debug.log");
        let archive = path_with_suffix(&path, ".1");
        std::fs::write(&archive, b"old archive").unwrap();
        std::fs::create_dir(path_with_suffix(&path, ".2")).unwrap();
        let first = b"first line\n";
        let policy = RotationPolicy {
            kind: RotationKind::Size,
            max_size_bytes: first.len() as u64,
            keep_count: 2,
        };
        let mut writer = SizeRotatingWriter::new(path.clone(), policy).unwrap();
        writer.write_all(first).unwrap();
        writer.write_all(b"next line\n").unwrap();

        assert_eq!(std::fs::read(&archive).unwrap(), first);
        assert_eq!(std::fs::read(&path).unwrap(), b"next line\n");
    }

    #[cfg(unix)]
    #[test]
    fn rotation_writer_follows_another_writers_rotation_on_the_next_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("worker.log");
        let rotated = path_with_suffix(&path, ".1");
        let policy = RotationPolicy {
            kind: RotationKind::Size,
            max_size_bytes: 1 << 30,
            keep_count: 2,
        };
        let mut writer = SizeRotatingWriter::new(path.clone(), policy).unwrap();
        writer.write_all(b"before\n").unwrap();
        std::fs::rename(&path, &rotated).unwrap();
        writer.write_all(b"after\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap_or_default(),
            "after\n"
        );
        assert_eq!(std::fs::read_to_string(&rotated).unwrap(), "before\n");
    }

    #[cfg(unix)]
    #[test]
    fn rotation_writer_reopens_when_another_writer_rotated_before_it_got_the_lock() {
        for replacement_is_full in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("worker.log");
            let policy = RotationPolicy {
                kind: RotationKind::Size,
                max_size_bytes: 64,
                keep_count: 2,
            };
            let mut late = SizeRotatingWriter::new(path.clone(), policy).unwrap();
            late.file.write_all(&[b'x'; 64]).unwrap();
            let mut winner = SizeRotatingWriter::new(path.clone(), policy).unwrap();
            assert!(path_with_suffix(&path, ".1").exists());
            if replacement_is_full {
                winner.file.write_all(&[b'y'; 64]).unwrap();
            }
            late.try_rotate().unwrap();
            late.file.write_all(b"after\n").unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
            assert_eq!(
                path_with_suffix(&path, ".2").exists(),
                replacement_is_full,
                "rotates again only when the replacement is full"
            );
        }
    }

    #[cfg(unix)]
    fn writer_with_a_full_log_and_a_stuck_lock(
        dir: &Path,
    ) -> (PathBuf, SizeRotatingWriter, std::fs::File) {
        let path = dir.join("worker.log");
        let policy = RotationPolicy {
            kind: RotationKind::Size,
            max_size_bytes: 1024,
            keep_count: 2,
        };
        let mut writer = SizeRotatingWriter::new(path.clone(), policy).unwrap();
        writer.file.write_all(&[b'x'; 1024]).unwrap();
        let lock = std::fs::File::create(path_with_suffix(&path, ".lock")).unwrap();
        lock.lock_exclusive().unwrap();
        (path, writer, lock)
    }

    #[cfg(unix)]
    #[test]
    fn rotation_writer_holds_lines_while_a_stuck_writer_keeps_the_rotation_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let (path, mut writer, lock) = writer_with_a_full_log_and_a_stuck_lock(tmp.path());

        let started = std::time::Instant::now();
        let lines = "line\n".repeat(400);
        writer.write_all(lines.as_bytes()).unwrap();
        writer.flush().unwrap();
        assert!(started.elapsed() < ROTATION_WAIT * 20, "every line waited");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 1024);

        let archive = path_with_suffix(&path, ".1");
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, [b'y'; 1024]).unwrap();
        lock.unlock().unwrap();
        writer.flush().unwrap();
        let replacement = std::fs::read(path_with_suffix(&path, ".2")).unwrap_or_default();
        assert!(replacement == [b'y'; 1024], "the full replacement grew");
        let replayed = std::fs::read_to_string(&archive).unwrap();
        assert!(replayed.len() < 1024 + "line\n".len());
        assert_eq!(replayed + &std::fs::read_to_string(&path).unwrap(), lines);
    }

    #[cfg(unix)]
    #[test]
    fn rotation_writer_keeps_line_order_when_the_lock_gets_stuck_again_during_a_replay() {
        let tmp = tempfile::tempdir().unwrap();
        let (path, mut writer, lock) = writer_with_a_full_log_and_a_stuck_lock(tmp.path());
        let mut lines: String = (0..50).map(|n| format!("line {n}\n")).collect();
        lines += &"z".repeat(MAX_HELD_BYTES - lines.len() - 1);
        lines.push('\n');
        writer.write_all(lines.as_bytes()).unwrap();
        writer.write_all(b"dropped\n").unwrap();

        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "y".repeat(1000)).unwrap();
        writer.flush().unwrap();
        let partial = std::fs::metadata(&path).unwrap().len();
        assert!((1024..1040).contains(&partial), "{partial} bytes");

        lock.unlock().unwrap();
        writer.flush().unwrap();
        let written: String = [".2", ".1", ""]
            .map(|suffix| std::fs::read_to_string(path_with_suffix(&path, suffix)).unwrap())
            .concat();
        let expected = lines + "1 log lines dropped while the log could not be written\n";
        assert!(written.trim_start_matches('y') == expected);
    }

    #[cfg(unix)]
    #[test]
    fn rotation_writer_counts_dropped_lines_without_waiting_for_each() {
        let tmp = tempfile::tempdir().unwrap();
        let (path, mut writer, lock) = writer_with_a_full_log_and_a_stuck_lock(tmp.path());
        let started = std::time::Instant::now();
        writer.write_all(&[b'z'; MAX_HELD_BYTES + 1]).unwrap();
        writer.write_all("line\n".repeat(400).as_bytes()).unwrap();
        assert!(started.elapsed() < ROTATION_WAIT * 20, "every line waited");
        lock.unlock().unwrap();
        writer.flush().unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "401 log lines dropped while the log could not be written\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rotation_writer_keeps_held_lines_when_a_replay_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let (path, mut writer, _lock) = writer_with_a_full_log_and_a_stuck_lock(tmp.path());
        writer.write_all(b"first\nsecond\n").unwrap();
        std::fs::write(&path, b"").unwrap();
        let writable = std::mem::replace(&mut writer.file, std::fs::File::open(&path).unwrap());
        writer.write_all(b"third\n").unwrap();
        assert!(writer.flush().is_err());
        writer.file = writable;
        writer.flush().unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "first\nsecond\nthird\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rotation_writer_finishes_a_half_written_line_without_repeating_it() {
        use std::io::Read;
        for (held_first, length) in [(true, MAX_HELD_BYTES), (false, 2 * MAX_HELD_BYTES)] {
            let tmp = tempfile::tempdir().unwrap();
            let (path, mut writer, _lock) = writer_with_a_full_log_and_a_stuck_lock(tmp.path());
            let mut line: String = (1..length / 8).map(|n| format!("{n:07} ")).collect();
            line += "the end\n";
            if held_first {
                writer.write_all(line.as_bytes()).unwrap();
            }
            std::fs::write(&path, b"").unwrap();

            let (full_disk, mut reader) = std::os::unix::net::UnixStream::pair().unwrap();
            full_disk.set_nonblocking(true).unwrap();
            let full_disk = std::fs::File::from(std::os::fd::OwnedFd::from(full_disk));
            let writable = std::mem::replace(&mut writer.file, full_disk);
            if !held_first {
                writer.write_all(line.as_bytes()).unwrap();
            }
            assert!(writer.flush().is_err());
            writer.file = writable;
            writer.flush().unwrap();

            let mut written = String::new();
            reader.read_to_string(&mut written).unwrap();
            assert!((1..line.len()).contains(&written.len()));
            written += &std::fs::read_to_string(&path).unwrap();
            assert!(written == line, "held first: {held_first}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn log_file_is_owner_only_whether_fresh_or_pre_existing() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let policy = RotationPolicy {
            kind: RotationKind::Size,
            max_size_bytes: 1 << 30,
            keep_count: 2,
        };
        let fresh = tmp.path().join("fresh.log");
        let existing = tmp.path().join("existing.log");
        std::fs::write(&existing, b"old").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();

        for path in [&fresh, &existing] {
            let _w = SizeRotatingWriter::new(path.clone(), policy).unwrap();
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
    }

    #[test]
    fn redact_strips_secret_values_and_keeps_keys() {
        let cases = [
            (
                "url https://h/?token=abc123&x=1",
                "url https://h/?token=[REDACTED]&x=1",
            ),
            ("TOKEN=abc", "TOKEN=[REDACTED]"),
            (
                "clone https://user:hunter2@example.com/acme failed",
                "clone https://[REDACTED]@example.com/acme failed",
            ),
            (
                "clone HTTPS://user:hunter2@example.com/acme failed",
                "clone HTTPS://[REDACTED]@example.com/acme failed",
            ),
            (
                "GET https://example.com?next=a@b#x@y",
                "GET https://example.com?next=a@b#x@y",
            ),
            ("passphrase=hunter2 next", "passphrase=[REDACTED] next"),
            (
                "passphrase = \"two words\" next",
                "passphrase = [REDACTED] next",
            ),
            (
                "Authorization: Bearer eyJ.abc.def",
                "Authorization: [REDACTED]",
            ),
            (
                "authorization: basic dXNlcjpwdw==",
                "authorization: [REDACTED]",
            ),
            ("Authorization: Token abc", "Authorization: [REDACTED]"),
            (
                "Authorization: Digest a=1, b=2",
                "Authorization: [REDACTED]",
            ),
            ("Authorization: abc123 next", "Authorization: [REDACTED]"),
            (
                r#"{"authorization": "Digest username=\"alice\", response=\"xyz\""}"#,
                r#"{"authorization": "[REDACTED]"}"#,
            ),
            (
                r"authorization='Digest a=\'b\' c' ok",
                r"authorization='[REDACTED]' ok",
            ),
            (
                r#"{"cookie": "a=\"b\"; c=d", "x": 1}"#,
                r#"{"cookie": [REDACTED], "x": 1}"#,
            ),
            (
                r#"{"token": "a\"b", "x": 1}"#,
                r#"{"token": [REDACTED], "x": 1}"#,
            ),
            (r"client_secret='it\'s' ok", r"client_secret=[REDACTED] ok"),
            (
                r#"Authorization: Digest username="alice", response="xyz""#,
                "Authorization: [REDACTED]",
            ),
            (
                r#"{"access_token":"s3cret","a":1}"#,
                r#"{"access_token":[REDACTED],"a":1}"#,
            ),
            ("api_key='k 1'", "api_key=[REDACTED]"),
            (
                "password=hunter2 client_secret=abc",
                "password=[REDACTED] client_secret=[REDACTED]",
            ),
            ("Cookie: sid=1; t=2", "Cookie: [REDACTED]"),
            (
                r#"{"authorization": "Bearer x", "cookie": "sid=1"}"#,
                r#"{"authorization": "[REDACTED]", "cookie": [REDACTED]}"#,
            ),
            (
                r#"authorization="Bearer x" ok"#,
                r#"authorization="[REDACTED]" ok"#,
            ),
            (
                "a token=1 and passphrase=2",
                "a token=[REDACTED] and passphrase=[REDACTED]",
            ),
            (
                "tokens=5 token_count=3 secrets=5 password_hash=x token=",
                "tokens=5 token_count=3 secrets=5 password_hash=x token=",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact(input), expected, "input: {input}");
        }
    }
}
