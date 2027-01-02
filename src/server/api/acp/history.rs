//! Read endpoints: transcript replay, context primer, workspace files, worker
//! log, and importable native sessions.

use serde::{Deserialize, Serialize};

use crate::acp::event_store::ReplaySnapshot;
use crate::acp::protocol::{
    ContextPrimerQuery, ContextPrimerResponse, FilesResponse, ReplayQuery, ReplayResponse,
};
use crate::server::api::sessions::cityhall_block_non_structured;
use crate::server::api::{find_instance, instance_exists};

use super::*;

const DEFAULT_REPLAY_PAGE: usize = 1000;
const MAX_REPLAY_PAGE: usize = 2000;

const WORKER_LOG_DEFAULT_TAIL: usize = 200;
const WORKER_LOG_MAX_TAIL: usize = 2000;
/// Read window cap so a runaway log cannot pin the daemon.
const WORKER_LOG_MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
/// A modal rereads task output every couple of seconds, so its window is far smaller than a log's.
const TASK_OUTPUT_MAX_READ_BYTES: u64 = 256 * 1024;

const MAX_LISTED_FILES: usize = 5000;

fn blocking_failed(context: &str, e: impl std::fmt::Display) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{context}: {e}")).into_response()
}

/// Workspace files for the @-mention picker.
pub async fn acp_files(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    let Some(inst) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    let root = PathBuf::from(&inst.project_path);
    let sandboxed = inst.is_sandboxed();
    match tokio::task::spawn_blocking(move || {
        list_session_files(&root, MAX_LISTED_FILES, sandboxed)
    })
    .await
    {
        Ok(Ok((files, truncated))) => Json(FilesResponse { files, truncated }).into_response(),
        Ok(Err(e)) => blocking_failed("file listing failed", e),
        Err(e) => blocking_failed("blocking task failed", e),
    }
}

const MAX_IGNORE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;

/// A Git input file, read non-blocking and only when it is a regular file.
enum Source {
    Missing,
    /// Larger than its cap. Rules read from it would be partial.
    TooBig,
    Bytes(Vec<u8>),
}

fn read_source(path: &std::path::Path, cap: u64) -> Source {
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = opts.open(path) else {
        return Source::Missing;
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Source::Missing;
    }
    let mut bytes = Vec::new();
    if file.take(cap + 1).read_to_end(&mut bytes).is_err() {
        return Source::Missing;
    }
    if bytes.len() as u64 > cap {
        return Source::TooBig;
    }
    Source::Bytes(bytes)
}

fn read_text(path: &std::path::Path) -> Option<String> {
    match read_source(path, MAX_IGNORE_FILE_BYTES) {
        Source::Bytes(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Source::Missing | Source::TooBig => None,
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

/// `core.excludesFile` as the repository's config leaves it.
#[derive(Default)]
enum ExcludesFile {
    #[default]
    Unset,
    /// Set to an empty value, which turns off every excludes file.
    Disabled,
    Path(PathBuf),
}

/// The keys the picker needs from the repository's own config.
#[derive(Default)]
struct LocalGitConfig {
    excludes_file: ExcludesFile,
    ignore_case: bool,
    worktree_config: bool,
    /// `extensions.objectFormat = sha256`, whose index holds 32-byte ids.
    sha256: bool,
}

impl LocalGitConfig {
    /// Applies raw config text over the values so far, as a later config file
    /// does in Git. `[include]` directives are never followed.
    fn apply(&mut self, config_text: &str) {
        let mut section = String::new();
        for raw_line in config_text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                if let Some(header) = rest.split(']').next() {
                    section = header.trim().to_ascii_lowercase();
                }
                continue;
            }
            let (key, val) = match line.split_once('=') {
                Some((key, val)) => (key.trim(), Some(parse_config_value(val))),
                None => (line.split([' ', '\t', '#', ';']).next().unwrap_or(""), None),
            };
            let key = key.to_ascii_lowercase();
            match (section.as_str(), key.as_str()) {
                ("core", "excludesfile") => {
                    if let Some(val) = val {
                        self.excludes_file = if val.is_empty() {
                            ExcludesFile::Disabled
                        } else {
                            ExcludesFile::Path(expand_tilde(&val))
                        };
                    }
                }
                ("core", "ignorecase") => self.ignore_case = config_bool(val.as_deref()),
                ("extensions", "worktreeconfig") => {
                    self.worktree_config = config_bool(val.as_deref());
                }
                ("extensions", "objectformat") => {
                    self.sha256 = val.is_some_and(|v| v.eq_ignore_ascii_case("sha256"));
                }
                _ => {}
            }
        }
    }

    #[cfg(test)]
    fn parse(config_text: &str) -> Self {
        let mut config = Self::default();
        config.apply(config_text);
        config
    }
}

/// A key with no value is true in Git config.
fn config_bool(val: Option<&str>) -> bool {
    val.is_none_or(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1"))
}

fn parse_config_value(raw: &str) -> String {
    let val = raw.trim();
    if let Some(inner) = val.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                }
                '"' => break,
                _ => out.push(c),
            }
        }
        out
    } else {
        val.split(['#', ';'])
            .next()
            .unwrap_or("")
            .trim()
            .to_string()
    }
}

/// The global excludes path from the user's Git config (system, XDG, global),
/// never from the repository's `.git/config`.
fn owner_excludes_file() -> Option<PathBuf> {
    if let Ok(cfg) = git2::Config::open_default() {
        if let Ok(path) = cfg.get_path("core.excludesFile") {
            return Some(path);
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("git").join("ignore"));
    }
    dirs::home_dir().map(|h| h.join(".config").join("git").join("ignore"))
}

/// Where a repository's worktree and metadata live, found without libgit2.
struct GitLayout {
    workdir: PathBuf,
    git_dir: PathBuf,
    common_dir: PathBuf,
}

impl GitLayout {
    /// Walks up from the canonical `root` as `git rev-parse` does, reading
    /// `.git` files and `commondir`.
    fn discover(canon_root: &std::path::Path) -> Option<Self> {
        for dir in canon_root.ancestors() {
            let dot_git = dir.join(".git");
            let Ok(meta) = std::fs::metadata(&dot_git) else {
                continue;
            };
            let git_dir = if meta.is_dir() {
                std::fs::canonicalize(&dot_git).ok()?
            } else if meta.is_file() {
                let text = read_text(&dot_git)?;
                let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
                std::fs::canonicalize(dir.join(target)).ok()?
            } else {
                return None;
            };
            if !git_dir.join("HEAD").exists() {
                continue;
            }
            let common_dir = match read_text(&git_dir.join("commondir")) {
                Some(text) => std::fs::canonicalize(git_dir.join(text.trim())).ok()?,
                None => git_dir.clone(),
            };
            return Some(Self {
                workdir: dir.to_path_buf(),
                git_dir,
                common_dir,
            });
        }
        None
    }
}

const MAX_LISTING_RULES: usize = 10_000;
const MAX_LISTING_BYTES: usize = 128 * 1024 * 1024;
/// Rule checks, counted before each candidate is matched, ignored or not.
const MAX_LISTING_CHECKS: usize = 2_000_000;

/// What one listing may spend on Git filtering, across every source and
/// repository it reads: rules, the bytes of matcher and tracked path storage,
/// and rule checks. Past it the listing runs without Git filtering at all,
/// since a partial rule set could hide a file Git shows.
#[derive(Clone, Copy)]
struct ListingBudget {
    rules: usize,
    bytes: usize,
    checks: usize,
    exhausted: bool,
}

impl Default for ListingBudget {
    fn default() -> Self {
        Self {
            rules: MAX_LISTING_RULES,
            bytes: MAX_LISTING_BYTES,
            checks: MAX_LISTING_CHECKS,
            exhausted: false,
        }
    }
}

/// Shared by the outer repository and any submodules a listing enters.
#[derive(Clone, Default)]
struct SharedBudget(std::rc::Rc<std::cell::Cell<ListingBudget>>);

impl SharedBudget {
    fn spend(&self, rules: usize, bytes: usize, checks: usize) -> bool {
        let mut budget = self.0.get();
        match (
            budget.rules.checked_sub(rules),
            budget.bytes.checked_sub(bytes),
            budget.checks.checked_sub(checks),
        ) {
            (Some(rules), Some(bytes), Some(checks)) if !budget.exhausted => {
                budget.rules = rules;
                budget.bytes = bytes;
                budget.checks = checks;
            }
            _ => budget.exhausted = true,
        }
        self.0.set(budget);
        !budget.exhausted
    }

    fn charge(&self, rules: usize, bytes: usize) -> bool {
        self.spend(rules, bytes, 0)
    }

    fn exhausted(&self) -> bool {
        self.0.get().exhausted
    }

    fn exhaust(&self) {
        let mut budget = self.0.get();
        budget.exhausted = true;
        self.0.set(budget);
    }

    #[cfg(test)]
    fn limited(rules: usize, bytes: usize, checks: usize) -> Self {
        Self(std::rc::Rc::new(std::cell::Cell::new(ListingBudget {
            rules,
            bytes,
            checks,
            exhausted: false,
        })))
    }
}

/// What the index tracks, by repository-relative path bytes joined with `/`
/// and folded to ASCII lowercase under `core.ignorecase`.
#[derive(Default)]
struct TrackedPaths {
    files: std::collections::HashSet<Vec<u8>>,
    /// Parents of tracked files and submodules.
    dirs: std::collections::HashSet<Vec<u8>>,
    submodules: std::collections::HashSet<Vec<u8>>,
}

/// Mode of an index entry that records a submodule's commit.
const GITLINK_MODE: u32 = 0o160000;
/// Mode of a sparse index entry that stands for a whole directory.
const SPARSE_DIR_MODE: u32 = 0o040000;

/// `None` means an index exists but cannot be read, or holds more than the
/// listing budget allows, so the caller lists without Git filtering rather
/// than hide tracked files.
fn load_tracked_paths(
    index_path: &std::path::Path,
    oid_len: usize,
    ignore_case: bool,
    budget: &SharedBudget,
) -> Option<TrackedPaths> {
    let mut tracked = TrackedPaths::default();
    let bytes = match read_source(index_path, MAX_INDEX_BYTES) {
        Source::Bytes(bytes) => bytes,
        Source::Missing if std::fs::symlink_metadata(index_path).is_err() => return Some(tracked),
        Source::Missing | Source::TooBig => return None,
    };
    let mut insert = |mode: u32, raw: &[u8]| -> Option<()> {
        let mut path = raw.strip_suffix(b"/").unwrap_or(raw).to_vec();
        if ignore_case {
            path.make_ascii_lowercase();
        }
        let mut end = path.len();
        while let Some(slash) = path[..end].iter().rposition(|&b| b == b'/') {
            if tracked.dirs.contains(&path[..slash]) {
                break;
            }
            budget
                .charge(0, slash)
                .then(|| tracked.dirs.insert(path[..slash].to_vec()))?;
            end = slash;
        }
        budget.charge(0, path.len()).then_some(())?;
        match mode & 0o170000 {
            GITLINK_MODE => tracked.submodules.insert(path),
            SPARSE_DIR_MODE => tracked.dirs.insert(path),
            _ => tracked.files.insert(path),
        };
        Some(())
    };
    for_each_index_entry(&bytes, oid_len, &mut insert)?;
    Some(tracked)
}

/// Calls `entry` with the mode and path of each entry of a version 2, 3 or
/// 4 index, reading the bytes directly so that nothing beyond one path is
/// held unless `entry` keeps it. `None` for a malformed index, one with a
/// mandatory extension this cannot apply (such as a split index's `link`),
/// or when `entry` declines.
fn for_each_index_entry(
    bytes: &[u8],
    oid_len: usize,
    entry: &mut impl FnMut(u32, &[u8]) -> Option<()>,
) -> Option<()> {
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    if bytes.get(..4)? != b"DIRC" {
        return None;
    }
    let version = word(4)?;
    let count = usize::try_from(word(8)?).ok()?;
    // Stat data, object id and flags, then at least one byte of path data.
    let fixed = 40 + oid_len + 2;
    if !(2..=4).contains(&version) || count > (bytes.len() - 12) / (fixed + 1) {
        return None;
    }
    let mut at = 12;
    let mut path = Vec::new();
    for _ in 0..count {
        let mode = word(at + 24)?;
        let flags = u16::from_be_bytes(bytes.get(at + fixed - 2..at + fixed)?.try_into().ok()?);
        let mut cursor = at + fixed;
        if flags & 0x4000 != 0 {
            if version < 3 {
                return None;
            }
            cursor += 2;
        }
        if version == 4 {
            // The path repeats the previous one minus a varint-counted tail.
            let (strip, used) = read_index_varint(bytes.get(cursor..)?)?;
            path.truncate(path.len().checked_sub(strip)?);
            cursor += used;
        } else {
            path.clear();
        }
        let name = bytes.get(cursor..)?;
        let len = name.iter().position(|&b| b == 0)?;
        path.extend_from_slice(&name[..len]);
        cursor += len + 1;
        if version < 4 {
            // 1 to 8 NULs pad the entry to a multiple of 8 bytes.
            cursor = at + ((cursor - 1 - at + 8) & !7);
        }
        entry(mode, &path)?;
        at = cursor;
    }
    // Extensions run up to the trailing checksum. One whose signature does
    // not start with an uppercase letter is mandatory.
    let end = bytes.len().checked_sub(oid_len)?;
    while at < end {
        let signature = bytes.get(at..at + 4)?;
        if !signature[0].is_ascii_uppercase() {
            return None;
        }
        let size = usize::try_from(word(at + 4)?).ok()?;
        at = at.checked_add(8 + size).filter(|&next| next <= end)?;
    }
    Some(())
}

/// Git's offset varint: 7 bits per byte, each continuation adding one.
fn read_index_varint(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value: usize = 0;
    for (i, &byte) in bytes.iter().enumerate().take(10) {
        if i > 0 {
            value = value.checked_add(1)?.checked_mul(128)?;
        }
        value |= usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

struct IgnoreRule {
    regex: regex::bytes::Regex,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

fn trim_trailing_unescaped_spaces(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && line[end - 1] == b' ' {
        let mut backslashes = 0;
        let mut k = end - 1;
        while k > 0 && line[k - 1] == b'\\' {
            backslashes += 1;
            k -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &line[..end]
}

const POSIX_CLASSES: &[&str] = &[
    "alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space",
    "upper", "xdigit",
];

/// A gitignore glob translated for matching.
enum Glob {
    Regex(regex::bytes::Regex),
    /// Git can never match it (an unclosed `[` or an unknown `[:class:]`).
    Never,
    /// Its regex would pass `MAX_RULE_REGEX_BYTES`.
    TooBig,
}

/// Bounds one rule's compiled regex. The listing budget charges an estimate
/// of the compiled size up front; this catches a pattern it underestimates.
const MAX_RULE_REGEX_BYTES: usize = 1024 * 1024;
/// Bounds one rule's lazy DFA cache, which the listing budget charges in full.
const MAX_RULE_CACHE_BYTES: usize = 32 * 1024;

/// One byte as a regex atom that matches exactly that byte.
fn byte_atom(byte: u8) -> String {
    if byte.is_ascii_alphanumeric() {
        char::from(byte).to_string()
    } else {
        format!("\\x{byte:02X}")
    }
}

/// Translates a gitignore glob with Git's wildmatch rules, byte by byte as
/// Git matches: `?` is one byte, and case folding is ASCII only.
fn glob_to_regex(pattern: &[u8], ignore_case: bool) -> Glob {
    let n = pattern.len();
    let mut re = String::with_capacity(n * 4 + 8);
    re.push_str("(?s-u)^");
    let mut i = 0;
    while i < n {
        match pattern[i] {
            b'\\' => {
                if i + 1 < n {
                    i += 1;
                    re.push_str(&byte_atom(pattern[i]));
                } else {
                    re.push_str(&byte_atom(b'\\'));
                }
            }
            b'*' => {
                let mut end = i;
                while end < n && pattern[end] == b'*' {
                    end += 1;
                }
                let starts_component = i == 0 || pattern[i - 1] == b'/';
                // Only a whole `**` component crosses directories.
                if end - i >= 2 && starts_component && end < n && pattern[end] == b'/' {
                    re.push_str("(?:.+/)?");
                    i = end;
                } else if end - i >= 2 && starts_component && end == n {
                    re.push_str(".*");
                    i = end - 1;
                } else {
                    re.push_str("[^/]*");
                    i = end - 1;
                }
            }
            b'?' => re.push_str("[^/]"),
            b'[' => {
                let Some((class, close)) = bracket_to_regex(pattern, i) else {
                    return Glob::Never;
                };
                re.push_str(&class);
                i = close;
            }
            byte => re.push_str(&byte_atom(byte)),
        }
        i += 1;
    }
    re.push('$');
    match regex::bytes::RegexBuilder::new(&re)
        .case_insensitive(ignore_case)
        .size_limit(MAX_RULE_REGEX_BYTES)
        .dfa_size_limit(MAX_RULE_CACHE_BYTES)
        .build()
    {
        Ok(regex) => Glob::Regex(regex),
        Err(regex::Error::CompiledTooBig(_)) => Glob::TooBig,
        Err(_) => Glob::Never,
    }
}

/// Translates the bracket expression opening at `start`, returning the regex
/// class and the index of its closing `]`. Each byte is scanned once.
fn bracket_to_regex(pattern: &[u8], start: usize) -> Option<(String, usize)> {
    let mut j = start + 1;
    let negated = matches!(pattern.get(j), Some(b'!' | b'^'));
    if negated {
        j += 1;
    }
    let mut set = String::new();
    let mut first = true;
    // The first `]` at or after the last `[:` searched from. A later `[:`
    // before it reuses it, so no byte is searched twice.
    let mut next_close: Option<usize> = None;
    loop {
        let c = *pattern.get(j)?;
        if c == b']' && !first {
            break;
        }
        first = false;
        let lo = if c == b'\\' {
            j += 1;
            *pattern.get(j)?
        } else if c == b'[' && pattern.get(j + 1) == Some(&b':') {
            let name_start = j + 2;
            let close = match next_close {
                Some(close) if close >= name_start => close,
                _ => name_start + pattern.get(name_start..)?.iter().position(|&c| c == b']')?,
            };
            next_close = Some(close);
            if close > name_start && pattern[close - 1] == b':' {
                let name = std::str::from_utf8(&pattern[name_start..close - 1]).ok()?;
                if !POSIX_CLASSES.contains(&name) {
                    return None;
                }
                set.push_str(&format!("[:{name}:]"));
                j = close + 1;
                continue;
            }
            b'['
        } else {
            c
        };
        if pattern.get(j + 1) == Some(&b'-') && pattern.get(j + 2).is_some_and(|&c| c != b']') {
            j += 2;
            let hi = if pattern[j] == b'\\' {
                j += 1;
                *pattern.get(j)?
            } else {
                pattern[j]
            };
            // Git matches nothing for a reversed range.
            if lo <= hi {
                set.push_str(&byte_atom(lo));
                set.push('-');
                set.push_str(&byte_atom(hi));
            }
        } else {
            set.push_str(&byte_atom(lo));
        }
        j += 1;
    }
    // A bracket expression never matches `/` in a path.
    let class = if negated {
        format!("[^/{set}]")
    } else {
        format!("[[{set}]&&[^/]]")
    };
    Some((class, j))
}

/// Rules compiled from one ignore source. Empty once `budget` runs out.
fn parse_ignore_rules(
    contents: &[u8],
    ignore_case: bool,
    budget: &SharedBudget,
) -> Vec<IgnoreRule> {
    let mut rules = Vec::new();
    for raw_line in contents.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let line = trim_trailing_unescaped_spaces(line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let (negated, pat) = match line.strip_prefix(b"!") {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let dir_only = pat.ends_with(b"/");
        let mut end = pat.len();
        while end > 0 && pat[end - 1] == b'/' {
            end -= 1;
        }
        let pat = &pat[..end];
        if pat.is_empty() {
            continue;
        }
        let anchored = pat.contains(&b'/');
        let pat = pat.strip_prefix(b"/").unwrap_or(pat);
        if pat.is_empty() {
            continue;
        }
        // A wildcard or class may compile to a wide class; literals stay
        // small, even case-folded. The lazy DFA cache is charged in full.
        let wildcards = pat
            .iter()
            .filter(|b| matches!(b, b'*' | b'?' | b'['))
            .count();
        let estimate = pat.len() * 64 + wildcards * 2048 + MAX_RULE_CACHE_BYTES;
        if !budget.charge(1, estimate) {
            return Vec::new();
        }
        match glob_to_regex(pat, ignore_case) {
            Glob::Regex(regex) => rules.push(IgnoreRule {
                regex,
                negated,
                dir_only,
                anchored,
            }),
            Glob::Never => {}
            // Dropping it could hide what a negation shows, so no rules at all.
            Glob::TooBig => {
                budget.exhaust();
                return Vec::new();
            }
        }
    }
    rules
}

/// Applies `rules` to a path, charging one check per rule first, so that
/// candidates Git ignores count too. False once the budget runs out.
fn apply_rules(
    rules: &[IgnoreRule],
    rel: &[u8],
    is_dir: bool,
    state: &mut Option<bool>,
    budget: &SharedBudget,
) -> bool {
    if rules.is_empty() {
        return true;
    }
    if !budget.spend(0, 0, rules.len()) {
        return false;
    }
    let basename = rel.rsplit(|&b| b == b'/').next().unwrap_or(rel);
    for rule in rules {
        if rule.dir_only && !is_dir {
            continue;
        }
        let matched = if rule.anchored {
            rule.regex.is_match(rel)
        } else {
            rule.regex.is_match(basename)
        };
        if matched {
            *state = Some(!rule.negated);
        }
    }
    true
}

/// How a listing reads its Git inputs, and what it may keep of them.
struct IgnoreSources<'a> {
    owner_excludes_override: Option<Option<&'a std::path::Path>>,
    budget: SharedBudget,
}

struct GitIgnore {
    workdir: PathBuf,
    root_prefix: PathBuf,
    budget: SharedBudget,
    ignore_case: bool,
    global_rules: Vec<IgnoreRule>,
    dir_rules: std::collections::HashMap<PathBuf, Vec<IgnoreRule>>,
    tracked: TrackedPaths,
}

impl GitIgnore {
    /// `worktree_root` asks for the repository whose worktree is exactly
    /// `root`, as for a submodule, rather than one found in a parent.
    fn open(
        root: &std::path::Path,
        sources: &IgnoreSources<'_>,
        worktree_root: bool,
    ) -> Option<Self> {
        let budget = &sources.budget;
        let canon_root = std::fs::canonicalize(root).ok()?;
        let layout = GitLayout::discover(&canon_root)?;
        if worktree_root && layout.workdir != canon_root {
            return None;
        }
        let root_prefix = canon_root.strip_prefix(&layout.workdir).ok()?.to_path_buf();

        let mut local_config = LocalGitConfig::default();
        if let Some(text) = read_text(&layout.common_dir.join("config")) {
            local_config.apply(&text);
        }
        if local_config.worktree_config {
            if let Some(text) = read_text(&layout.git_dir.join("config.worktree")) {
                local_config.apply(&text);
            }
        }
        let ignore_case = local_config.ignore_case;

        let owner_excludes = match sources.owner_excludes_override {
            Some(override_path) => override_path.map(PathBuf::from),
            None => owner_excludes_file(),
        };
        let excludes_file = match local_config.excludes_file {
            ExcludesFile::Disabled => None,
            ExcludesFile::Path(local_path) if local_path.is_absolute() => Some(local_path),
            ExcludesFile::Path(local_path) => Some(layout.workdir.join(local_path)),
            ExcludesFile::Unset => owner_excludes,
        };
        let mut global_rules = Vec::new();
        let info_exclude = layout.common_dir.join("info").join("exclude");
        for source in excludes_file.iter().chain([&info_exclude]) {
            match read_source(source, MAX_IGNORE_FILE_BYTES) {
                Source::Bytes(contents) => {
                    global_rules.extend(parse_ignore_rules(&contents, ignore_case, budget));
                }
                Source::Missing => {}
                Source::TooBig => budget.exhaust(),
            }
        }

        let oid_len = if local_config.sha256 { 32 } else { 20 };
        let tracked =
            load_tracked_paths(&layout.git_dir.join("index"), oid_len, ignore_case, budget)?;

        let mut gi = Self {
            workdir: layout.workdir,
            root_prefix,
            budget: budget.clone(),
            ignore_case,
            global_rules,
            dir_rules: std::collections::HashMap::new(),
            tracked,
        };

        // Load root `.gitignore` and check whether `root` itself (or any
        // ancestor between workdir and root) is ignored by the outer repo.
        gi.ensure_dir_loaded(std::path::Path::new(""));
        if !gi.root_prefix.as_os_str().is_empty() {
            let mut ancestor = PathBuf::new();
            for component in gi.root_prefix.clone().components() {
                ancestor.push(component);
                if gi.matches_ignore(&ancestor, true) {
                    return None;
                }
                gi.ensure_dir_loaded(&ancestor);
            }
        }

        (!gi.budget.exhausted()).then_some(gi)
    }

    fn ensure_dir_loaded(&mut self, repo_dir: &std::path::Path) {
        if self.dir_rules.contains_key(repo_dir) {
            return;
        }
        let gitignore_path = if repo_dir.as_os_str().is_empty() {
            self.workdir.join(".gitignore")
        } else {
            self.workdir.join(repo_dir).join(".gitignore")
        };
        // Git does not follow a symlinked `.gitignore` in the worktree.
        let is_symlink = std::fs::symlink_metadata(&gitignore_path)
            .is_ok_and(|meta| meta.file_type().is_symlink());
        let rules = if is_symlink {
            Vec::new()
        } else {
            match read_source(&gitignore_path, MAX_IGNORE_FILE_BYTES) {
                Source::Bytes(contents) => {
                    parse_ignore_rules(&contents, self.ignore_case, &self.budget)
                }
                Source::Missing => Vec::new(),
                // Partial rules could hide what a negation in it shows.
                Source::TooBig => {
                    self.budget.exhaust();
                    Vec::new()
                }
            }
        };
        self.dir_rules.insert(repo_dir.to_path_buf(), rules);
    }

    fn repo_rel(&self, rel: &std::path::Path) -> PathBuf {
        if self.root_prefix.as_os_str().is_empty() {
            rel.to_path_buf()
        } else if rel.as_os_str().is_empty() {
            self.root_prefix.clone()
        } else {
            self.root_prefix.join(rel)
        }
    }

    /// The tracked-path key for `repo_rel`, folded as the index keys are.
    fn tracked_key(&self, repo_rel: &std::path::Path) -> Vec<u8> {
        let mut key = path_to_slash_bytes(repo_rel);
        if self.ignore_case {
            key.make_ascii_lowercase();
        }
        key
    }

    fn matches_ignore(&mut self, repo_rel: &std::path::Path, is_dir: bool) -> bool {
        let mut state: Option<bool> = None;
        let full = path_to_slash_bytes(repo_rel);
        let budget = self.budget.clone();
        if !apply_rules(&self.global_rules, &full, is_dir, &mut state, &budget) {
            return false;
        }

        // Apply `.gitignore` rules from repo workdir down to `repo_rel.parent()`.
        let mut bases = vec![PathBuf::new()];
        if let Some(parent) = repo_rel.parent() {
            let mut cur = PathBuf::new();
            for comp in parent.components() {
                cur.push(comp);
                bases.push(cur.clone());
            }
        }
        for base in bases {
            self.ensure_dir_loaded(&base);
            let Some(rules) = self.dir_rules.get(&base) else {
                continue;
            };
            let rel_to_base = if base.as_os_str().is_empty() {
                std::borrow::Cow::Borrowed(full.as_slice())
            } else if let Ok(stripped) = repo_rel.strip_prefix(&base) {
                std::borrow::Cow::Owned(path_to_slash_bytes(stripped))
            } else {
                continue;
            };
            if !apply_rules(rules, &rel_to_base, is_dir, &mut state, &budget) {
                return false;
            }
        }
        state.unwrap_or(false)
    }

    /// A submodule is entered whatever this repository's rules say; its own
    /// index and rules decide what inside it is shown.
    fn is_submodule(&self, rel: &std::path::Path) -> bool {
        self.tracked
            .submodules
            .contains(&self.tracked_key(&self.repo_rel(rel)))
    }

    /// Evaluate a candidate entry during traversal.
    /// Returns `(skip, enter_as_ignored_dir)`.
    fn check_entry(
        &mut self,
        rel: &std::path::Path,
        is_dir: bool,
        in_ignored_dir: bool,
    ) -> (bool, bool) {
        let repo_rel = self.repo_rel(rel);
        let key = self.tracked_key(&repo_rel);
        if is_dir {
            let ignored = in_ignored_dir || self.matches_ignore(&repo_rel, true);
            if ignored {
                if self.tracked.dirs.contains(&key) {
                    (false, true)
                } else {
                    (true, false)
                }
            } else {
                (false, false)
            }
        } else {
            if self.tracked.files.contains(&key) {
                return (false, false);
            }
            let ignored = in_ignored_dir || self.matches_ignore(&repo_rel, false);
            (ignored, false)
        }
    }
}

/// The native bytes of `path`, with `/` between components as Git writes them.
fn path_to_slash_bytes(path: &std::path::Path) -> Vec<u8> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if std::path::MAIN_SEPARATOR == '/' {
        bytes.to_vec()
    } else {
        bytes
            .iter()
            .map(|&b| {
                if b == std::path::MAIN_SEPARATOR as u8 {
                    b'/'
                } else {
                    b
                }
            })
            .collect()
    }
}

/// Relative file paths under `root`, skipping dotfiles, build/VCS dirs, and
/// Git-ignored entries when `root` is inside a Git repository.
/// Entries are walked in name order so the capped subset is deterministic.
#[cfg(test)]
fn list_files(root: &std::path::Path, cap: usize) -> std::io::Result<(Vec<String>, bool)> {
    list_files_with_excludes(root, cap, None)
}

/// The picker's listing for a Session. A sandboxed Session is listed without
/// Git filtering: its Git inputs are files it can change, and the mount they
/// live under cannot be tied to what the runtime mounted.
fn list_session_files(
    root: &std::path::Path,
    cap: usize,
    sandboxed: bool,
) -> std::io::Result<(Vec<String>, bool)> {
    if sandboxed {
        return Ok(walk_files(root, cap, None).unwrap_or_default());
    }
    list_files_with_excludes(root, cap, None)
}

fn list_files_with_excludes(
    root: &std::path::Path,
    cap: usize,
    owner_excludes_override: Option<Option<&std::path::Path>>,
) -> std::io::Result<(Vec<String>, bool)> {
    let sources = IgnoreSources {
        owner_excludes_override,
        budget: SharedBudget::default(),
    };
    // A listing that runs out of budget is walked again without Git filtering.
    let listed = walk_files(root, cap, Some(&sources))
        .or_else(|| walk_files(root, cap, None))
        .unwrap_or_default();
    Ok(listed)
}

/// `None` when Git filtering ran out of budget part way.
fn walk_files(
    root: &std::path::Path,
    cap: usize,
    sources: Option<&IgnoreSources<'_>>,
) -> Option<(Vec<String>, bool)> {
    const SKIP_DIRS: &[&str] = &[
        ".git",
        "node_modules",
        "target",
        "dist",
        "build",
        ".next",
        ".venv",
        ".cache",
        ".turbo",
        ".idea",
        ".vscode",
    ];
    let over_budget = || sources.is_some_and(|sources| sources.budget.exhausted());
    // One Git context per repository entered: the listing's own, then one per
    // submodule, each with the directory its paths are relative to.
    let mut contexts: Vec<(PathBuf, Option<GitIgnore>)> = vec![(
        root.to_path_buf(),
        sources.and_then(|sources| GitIgnore::open(root, sources, false)),
    )];
    if over_budget() {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    let mut stack: Vec<(PathBuf, bool, usize)> = vec![(root.to_path_buf(), false, 0)];
    let mut truncated = false;
    while let Some((dir, in_ignored_dir, context)) = stack.pop() {
        if out.len() >= cap {
            truncated = true;
            break;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = read.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') || SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let (base, git_ignore) = &mut contexts[context];
            let Ok(rel_in_repo) = path.strip_prefix(base.as_path()) else {
                continue;
            };
            let (skip, child_ignored_dir) = match git_ignore.as_mut() {
                Some(gi) if ft.is_dir() && gi.is_submodule(rel_in_repo) => {
                    let submodule =
                        sources.and_then(|sources| GitIgnore::open(&path, sources, true));
                    if over_budget() {
                        return None;
                    }
                    contexts.push((path.clone(), submodule));
                    stack.push((path, false, contexts.len() - 1));
                    continue;
                }
                Some(gi) => gi.check_entry(rel_in_repo, ft.is_dir(), in_ignored_dir),
                None => (false, false),
            };
            if over_budget() {
                return None;
            }
            if skip {
                continue;
            }
            if ft.is_dir() {
                stack.push((path, child_ignored_dir, context));
            } else if ft.is_file() {
                out.push(rel.to_string_lossy().to_string());
                if out.len() >= cap {
                    truncated = true;
                    break;
                }
            }
        }
    }
    out.sort();
    Some((out, truncated))
}

#[derive(Debug, Deserialize)]
pub struct WorkerLogQuery {
    pub tail: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct WorkerLogResponse {
    pub path: String,
    pub exists: bool,
    pub tail: String,
    pub lines_returned: usize,
    /// The file exceeded the read window, so the tail starts mid-file.
    pub truncated: bool,
}

/// Tail of the per-session runner log (what `aoe acp logs` reads).
pub async fn acp_worker_log(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<WorkerLogQuery>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    if !instance_exists(&state, &id).await {
        return session_not_found();
    }
    let log_path = match crate::process::worker_registry::log_path_for(&id) {
        Ok(p) => p,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, format!("invalid session id: {e}")).into_response();
        }
    };
    let tail = q
        .tail
        .unwrap_or(WORKER_LOG_DEFAULT_TAIL)
        .clamp(1, WORKER_LOG_MAX_TAIL);
    let path = log_path.display().to_string();
    match tokio::task::spawn_blocking(move || read_log_tail(&log_path, tail)).await {
        Ok(Ok((lines, truncated, exists))) => Json(WorkerLogResponse {
            path,
            exists,
            tail: lines.join("\n"),
            lines_returned: lines.len(),
            truncated,
        })
        .into_response(),
        Ok(Err(e)) => blocking_failed("worker log read failed", e),
        Err(e) => blocking_failed("blocking task failed", e),
    }
}

/// The last `tail` lines within the read window, as `(lines, truncated, exists)`.
pub(crate) fn read_log_tail(
    path: &std::path::Path,
    tail: usize,
) -> std::io::Result<(Vec<String>, bool, bool)> {
    match std::fs::File::open(path) {
        Ok(file) => read_tail(file, tail, WORKER_LOG_MAX_READ_BYTES),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), false, false)),
        Err(e) => Err(e),
    }
}

fn read_tail(
    mut file: std::fs::File,
    tail: usize,
    max_bytes: u64,
) -> std::io::Result<(Vec<String>, bool, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.metadata()?.len();
    let read_from = len.saturating_sub(max_bytes);
    let truncated = len > max_bytes;

    // The first line is partial unless the window starts right after a newline.
    let prev_is_newline = if truncated && read_from > 0 {
        let mut prev_byte = [0u8; 1];
        file.seek(SeekFrom::Start(read_from - 1))?;
        file.read_exact(&mut prev_byte)?;
        prev_byte[0] == b'\n'
    } else {
        false
    };

    file.seek(SeekFrom::Start(read_from))?;
    let window_len = len - read_from;
    let mut raw = Vec::with_capacity(window_len as usize);
    // `take` keeps a concurrent append from growing past the window.
    (&mut file).take(window_len).read_to_end(&mut raw)?;
    let buf = String::from_utf8_lossy(&raw);
    let mut lines: Vec<String> = buf.lines().map(|l| l.to_string()).collect();
    if truncated && !prev_is_newline && !lines.is_empty() {
        lines.remove(0);
    }
    let start = lines.len().saturating_sub(tail);
    Ok((lines[start..].to_vec(), truncated, true))
}

const TASK_OUTPUT_TAIL_LINES: usize = 5000;

#[derive(Debug, Serialize)]
pub struct TaskOutputResponse {
    /// False when the file is gone or lives off this host (sandboxed session).
    pub exists: bool,
    pub output: String,
    /// The output was cut: the file exceeded the read window or the line cap, so only its end is shown.
    pub truncated: bool,
}

/// Tail of a background shell's output file. The path is rebuilt from the
/// session and task ids, never taken from the client or the agent.
pub async fn acp_task_output(
    State(state): State<Arc<AppState>>,
    Path((id, task_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    let Some(inst) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    let claude_session = current_conversation_id(
        inst.acp_session_id.as_deref(),
        inst.agent_session_id.as_deref(),
    )
    .unwrap_or_default()
    .to_owned();
    let found = tokio::task::spawn_blocking(move || {
        let root = PathBuf::from("/tmp").join(format!("claude-{}", nix::unistd::getuid().as_raw()));
        match open_task_output(&root, &claude_session, &task_id) {
            Some(file) => read_task_tail(file),
            None => Ok((Vec::new(), false, false)),
        }
    })
    .await;
    match found {
        Ok(Ok((lines, truncated, exists))) => Json(TaskOutputResponse {
            exists,
            output: lines.join("\n"),
            truncated,
        })
        .into_response(),
        Ok(Err(e)) => blocking_failed("task output read failed", e),
        Err(e) => blocking_failed("blocking task failed", e),
    }
}

/// The task output tail; `truncated` also covers the line cap, not only the
/// byte window.
fn read_task_tail(file: std::fs::File) -> std::io::Result<(Vec<String>, bool, bool)> {
    // One extra line tells whether the line cap cut the output too.
    let (mut lines, truncated, exists) =
        read_tail(file, TASK_OUTPUT_TAIL_LINES + 1, TASK_OUTPUT_MAX_READ_BYTES)?;
    let cut = lines.len() > TASK_OUTPUT_TAIL_LINES;
    if cut {
        lines.remove(0);
    }
    Ok((lines, truncated || cut, exists))
}

/// The live structured conversation: the ACP assignment wins over a legacy
/// terminal id, which is unset on a fresh session and stale after a new one.
fn current_conversation_id<'a>(acp: Option<&'a str>, legacy: Option<&'a str>) -> Option<&'a str> {
    [acp, legacy]
        .into_iter()
        .flatten()
        .find(|id| !id.is_empty())
}

fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Opens `<root>/<project>/<session>/tasks/<task>.output`, where Claude Code
/// writes a backgrounded command's output under `/tmp/claude-<uid>`. Every
/// component is opened relative to its parent without following symlinks, and
/// the opened file must be a regular one, so a swapped path can neither
/// escape the tree nor block the read on a FIFO.
fn open_task_output(
    root: &std::path::Path,
    session_id: &str,
    task_id: &str,
) -> Option<std::fs::File> {
    use nix::fcntl::{open, openat, OFlag};
    use nix::sys::stat::{fstat, Mode, SFlag};
    if !is_plain_id(session_id) || !is_plain_id(task_id) {
        tracing::debug!(target: "acp", "task output: rejected non-plain session or task id");
        return None;
    }
    let dir_flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY;
    let root_fd = open(root, dir_flags, Mode::empty())
        .inspect_err(|e| tracing::debug!(target: "acp", root = %root.display(), "task output: cannot open root: {e}"))
        .ok()?;
    // Another user's or a shared-writable root could serve forged output.
    let root_stat = fstat(&root_fd).ok()?;
    if root_stat.st_uid != nix::unistd::getuid().as_raw() || root_stat.st_mode & 0o022 != 0 {
        tracing::debug!(target: "acp", root = %root.display(), "task output: root owned by another user or group/world writable");
        return None;
    }
    let file_name = format!("{task_id}.output");
    std::fs::read_dir(root).ok()?.flatten().find_map(|project| {
        let project_fd = openat(
            &root_fd,
            project.file_name().as_os_str(),
            dir_flags,
            Mode::empty(),
        )
        .ok()?;
        let session_fd = openat(&project_fd, session_id, dir_flags, Mode::empty()).ok()?;
        let tasks_fd = openat(&session_fd, "tasks", dir_flags, Mode::empty()).ok()?;
        let file_fd = openat(
            &tasks_fd,
            file_name.as_str(),
            OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_NONBLOCK,
            Mode::empty(),
        )
        .ok()?;
        let kind = SFlag::from_bits_truncate(fstat(&file_fd).ok()?.st_mode as _) & SFlag::S_IFMT;
        if kind != SFlag::S_IFREG {
            tracing::debug!(target: "acp", "task output: leaf is not a regular file");
            return None;
        }
        Some(std::fs::File::from(file_fd))
    })
}

/// A markdown recap of the persisted transcript, offered after a failed
/// `session/load` left the agent without context (#1004).
pub async fn acp_context_primer(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<ContextPrimerQuery>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    let events = match state.acp_event_store.replay_before(&id, q.before_seq) {
        Ok(events) => events,
        Err(error) => return blocking_failed("retained transcript read failed", error),
    };
    let primer = crate::acp::context_primer::build_context_primer(
        events
            .iter()
            .map(|stored| (stored.seq, stored.event.as_ref())),
        crate::acp::context_primer::PrimerOptions {
            before_seq: Some(q.before_seq),
            ..Default::default()
        },
    );
    Json(ContextPrimerResponse {
        primer: primer.text,
        included_event_count: primer.included_event_count,
        included_turn_count: primer.included_turn_count,
        truncated: primer.truncated,
        max_chars: primer.max_chars,
        unprocessed_prompt: primer.unprocessed_prompt,
    })
    .into_response()
}

/// Events read per batch when looking below a `view=rows` page.
const ROWS_PRIOR_BATCH: usize = 256;

/// Only an identified chunk before the page's first user turn can use an older marker.
fn prior_message_marker_for_page<'a>(
    events: impl IntoIterator<Item = &'a crate::acp::event_store::StoredEvent>,
    lookup: impl FnOnce(u64) -> anyhow::Result<Option<crate::acp::event_store::StoredEvent>>,
) -> anyhow::Result<Option<crate::acp::event_store::StoredEvent>> {
    use crate::acp::state::Event;
    let mut events = events.into_iter().peekable();
    let Some(first) = events.peek().map(|event| event.seq) else {
        return Ok(None);
    };
    for stored in events {
        match stored.event.as_ref() {
            Event::AgentMessageChunk {
                message_id: Some(_),
                ..
            }
            | Event::AgentMessageImage {
                message_id: Some(_),
                ..
            } => return lookup(first),
            Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. } => return Ok(None),
            _ => {}
        }
    }
    Ok(None)
}

/// The latest event below `before` that says which agent message a page
/// continues: a chunk with a message id, or a user turn, which resets it.
/// Walks retained history backward in batches until one is found.
fn prior_message_marker(
    store: &crate::acp::event_store::EventStore,
    session_id: &str,
    before: u64,
    batch: usize,
) -> anyhow::Result<Option<crate::acp::event_store::StoredEvent>> {
    let mut cursor = before;
    loop {
        let page = store.replay_page_before(session_id, cursor, Some(batch))?;
        let marker = page.events.iter().rev().find(|stored| {
            matches!(
                stored.event.as_ref(),
                crate::acp::state::Event::AgentMessageChunk {
                    message_id: Some(_),
                    ..
                } | crate::acp::state::Event::AgentMessageImage {
                    message_id: Some(_),
                    ..
                } | crate::acp::state::Event::UserPromptSent { .. }
                    | crate::acp::state::Event::UserDiffCommentsPrompt { .. }
            )
        });
        if let Some(stored) = marker {
            return Ok(Some(stored.clone()));
        }
        match page.last_scanned_seq {
            Some(next) if page.has_more && next < cursor => cursor = next,
            _ => return Ok(None),
        }
    }
}

/// The chunks right below `before`, oldest first, of the message or thought
/// `events` continues. Failed handoffs, in the page or below it, don't end it.
fn chunk_run_before(
    store: &crate::acp::event_store::EventStore,
    session_id: &str,
    before: u64,
    events: &[crate::acp::event_store::StoredEvent],
    batch: usize,
) -> anyhow::Result<Vec<crate::acp::event_store::StoredEvent>> {
    use crate::acp::state::Event;
    let kind = |event: &Event| match event {
        Event::AgentMessageChunk { .. } | Event::AgentMessageImage { .. } => Some(true),
        Event::AgentThoughtChunk { .. } => Some(false),
        _ => None,
    };
    let labels_only = |event: &Event| matches!(event, Event::PromptHandoffFailed { .. });
    let mut run = Vec::new();
    let first = events.iter().find(|stored| !labels_only(&stored.event));
    let Some(open) = first.and_then(|stored| kind(&stored.event)) else {
        return Ok(run);
    };
    let mut cursor = before;
    loop {
        let page = store.replay_page_before(session_id, cursor, Some(batch))?;
        for stored in page.events.into_iter().rev() {
            if labels_only(&stored.event) {
                continue;
            }
            if kind(&stored.event) != Some(open) {
                run.reverse();
                return Ok(run);
            }
            run.push(stored);
        }
        match page.last_scanned_seq {
            Some(next) if page.has_more && next < cursor => cursor = next,
            _ => {
                run.reverse();
                return Ok(run);
            }
        }
    }
}

fn page_model(
    store: &crate::acp::event_store::EventStore,
    session_id: &str,
    events: &[crate::acp::event_store::StoredEvent],
) -> anyhow::Result<crate::acp::transcript::TranscriptModel> {
    use crate::acp::transcript::TranscriptModel;
    let Some(first) = events.first() else {
        return Ok(TranscriptModel::new());
    };
    let lowest = first.seq;
    if let Some(grouping) = store.transcript_grouping_before(session_id, lowest) {
        return Ok(TranscriptModel::from_grouping(grouping, lowest - 1));
    }
    let mut model = TranscriptModel::new();
    let run = chunk_run_before(store, session_id, lowest, events, ROWS_PRIOR_BATCH)?;
    if let Some(prior) = prior_message_marker_for_page(run.iter().chain(events), |lowest| {
        prior_message_marker(store, session_id, lowest, ROWS_PRIOR_BATCH)
    })? {
        model.observe_prior(prior.seq, &prior.event, &prior.metadata);
    }
    model.observe_run(&run);
    // Last, since the marker observed above may be older than the Turn's boundary.
    model.set_unprompted_turn(store.unprompted_turn_before(session_id, lowest));
    model.set_imported(store.imported_before(session_id, lowest));
    Ok(model)
}

/// Paged transcript replay from the durable event store. `before` pages
/// backward; `view=rows` returns the page folded into transcript rows with
/// identical paging metadata.
pub async fn acp_replay(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<ReplayQuery>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    let limit = q
        .limit
        .map(|l| l as usize)
        .unwrap_or(DEFAULT_REPLAY_PAGE)
        .clamp(1, MAX_REPLAY_PAGE);
    let backward = q.before.is_some();
    let (snapshot, history_identity) = if q.view.as_deref() == Some("retained") {
        match state.acp_event_store.retained_page(
            &id,
            q.since,
            q.before,
            limit,
            q.history_identity.as_deref(),
        ) {
            Ok(Some((page, identity))) => (ReplaySnapshot { page, floor: None }, Some(identity)),
            Ok(None) => {
                return (StatusCode::CONFLICT, "retained history changed during read")
                    .into_response()
            }
            Err(error) => return blocking_failed("retained history read failed", error),
        }
    } else {
        let snapshot = match q.before {
            Some(before) => {
                match state
                    .acp_event_store
                    .replay_page_before(&id, before, Some(limit))
                {
                    Ok(page) => ReplaySnapshot { page, floor: None },
                    Err(error) => return blocking_failed("replay read failed", error),
                }
            }
            None => match state
                .acp_event_store
                .replay_page_with_floor(&id, q.since, Some(limit))
            {
                Ok(snapshot) => snapshot,
                Err(error) => return blocking_failed("replay read failed", error),
            },
        };
        (snapshot, None)
    };
    let ReplaySnapshot { mut page, floor } = snapshot;
    let recorded = std::mem::take(&mut page.recorded_at);
    let (highest_seq, lowest_seq, next_cursor, has_more) = (
        page.highest_seq,
        page.lowest_seq,
        page.last_scanned_seq,
        page.has_more,
    );
    let (frames, rows, recorded_at) = if q.view.as_deref() == Some("rows") {
        let mut model = match page_model(&state.acp_event_store, &id, &page.events) {
            Ok(model) => model,
            Err(error) => return blocking_failed("prior history read failed", error),
        };
        for stored in &page.events {
            model.apply_recorded_event(
                stored.seq,
                &stored.event,
                recorded.get(&stored.seq).copied(),
                &stored.metadata,
            );
        }
        let sent = model.rows().iter().filter(|r| r.prompt_seq.is_some());
        let prompts: Vec<_> = sent.map(|r| r.id.as_str()).collect();
        let last = page.events.last().map_or(0, |stored| stored.seq);
        if last < highest_seq && !prompts.is_empty() {
            let store = &state.acp_event_store;
            let Some(later) = store.handoffs_after(&id, last, &prompts) else {
                return blocking_failed("replay read failed", "later handoffs");
            };
            // Each is about a row the page has: a failure labels it, a retry replaces it.
            for (stored, at) in later {
                model.apply_recorded_event(stored.seq, &stored.event, at, &stored.metadata);
            }
        }
        (Vec::new(), Some(model.rows().to_vec()), Default::default())
    } else {
        let handoffs = q.handoffs == Some(1);
        page.events
            .retain(|stored| stored.event.in_raw_stream(true, handoffs));
        // Only the retained reader folds frames, so only it gets their times, and
        // only the frames sent: a scan also reads rows past the page and rows it can't decode.
        let times = match history_identity {
            Some(_) => page
                .events
                .iter()
                .filter_map(|stored| Some((stored.seq, *recorded.get(&stored.seq)?)))
                .collect(),
            None => Default::default(),
        };
        let frames = page
            .events
            .into_iter()
            .map(|stored| {
                crate::server::AcpBroadcastFrame::from_qualified(
                    id.clone(),
                    stored.seq,
                    stored.event,
                    &stored.metadata,
                    None,
                    None,
                    None,
                )
            })
            .collect();
        (frames, None, times)
    };
    let lost = !backward && crate::acp::event_store::cursor_evicted(q.since, floor);
    Json(ReplayResponse {
        frames,
        lost,
        highest_seq,
        lowest_seq,
        next_cursor,
        has_more,
        recorded_at,
        rows,
        history_identity,
    })
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct ImportableSessionsQuery {
    pub agent: String,
    /// The wizard's selected profile, so the list reads the store create will re-list from.
    pub profile: Option<String>,
}

/// Native sessions `agent` can import, newest first, minus the ones AoE owns. Claude reads its
/// disk store; any other built-in agent answers ACP `session/list`. `import` is the create the
/// list is for, if any.
pub(crate) async fn importable_sessions(
    state: &AppState,
    agent: &str,
    profile: &str,
    import: Option<crate::acp::session_listing::ImportLaunch>,
) -> Result<crate::session::import::ImportableList, crate::acp::acp_client::ListSessionsError> {
    use crate::acp::acp_client::ListSessionsError;
    use crate::session::import::{retain_importable, worktree_dir_markers, Owned};
    if !crate::server::api::agent_policy().await.allows(agent) {
        return Err(ListSessionsError::NotAllowed);
    }
    let join_failed = |e: tokio::task::JoinError| ListSessionsError::Failed(e.to_string());
    let markers = tokio::task::spawn_blocking(worktree_dir_markers)
        .await
        .map_err(join_failed)?;
    let owned = {
        let instances = state.instances.read().await;
        Owned::new(&instances, markers)
    };
    if !matches!(agent, "claude" | "claude-code") {
        let listed =
            crate::acp::session_listing::list_agent_sessions(agent, profile, import, &owned)
                .await?;
        return Ok(retain_importable(listed.sessions, &owned, listed.truncated));
    }
    if !crate::session::claude_import::disk_import_allowed(
        &crate::acp::AgentRegistry::with_defaults(),
        agent,
    ) {
        return Err(ListSessionsError::Unsupported);
    }
    let scanned = tokio::task::spawn_blocking(crate::session::claude_import::scan_sessions)
        .await
        .map_err(join_failed)?;
    Ok(retain_importable(
        scanned.into_iter().map(Into::into).collect(),
        &owned,
        false,
    ))
}

pub(crate) fn list_error_response(e: crate::acp::acp_client::ListSessionsError) -> Response {
    use crate::acp::acp_client::ListSessionsError as E;
    let (status, code) = match &e {
        E::UnknownAgent => (StatusCode::BAD_REQUEST, "unknown_agent"),
        E::NotInstalled => (StatusCode::BAD_REQUEST, "agent_not_installed"),
        E::NotAllowed => (StatusCode::FORBIDDEN, "agent_not_allowed"),
        E::Unsupported => (StatusCode::UNPROCESSABLE_ENTITY, "list_unsupported"),
        E::OtherAdapter => (StatusCode::UNPROCESSABLE_ENTITY, "import_other_adapter"),
        E::PluginChanged | E::Timeout(_) | E::Failed(_) => (StatusCode::BAD_GATEWAY, "list_failed"),
    };
    crate::server::api::api_error(status, code, e.to_string())
}

/// Blocked in read-only mode: it exposes titles and paths outside AoE state (#2276).
pub async fn list_importable_sessions(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(q): axum::extract::Query<ImportableSessionsQuery>,
) -> impl IntoResponse {
    // Native session discovery exposes titles and paths outside this mode's scope.
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let _namespace = state.profile_namespace.read().await;
    let profile = q.profile.filter(|p| !p.is_empty());
    if let Some(resp) = profile
        .as_deref()
        .and_then(crate::server::api::unknown_profile_response)
    {
        return resp;
    }
    let profile = profile.unwrap_or_else(|| state.served_profile().clone());
    match importable_sessions(&state, &q.agent, &profile, None).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => list_error_response(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::state::Event;
    use std::io::Write;

    #[test]
    fn task_output_is_opened_beneath_the_tree_as_a_regular_file() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let tasks = root.path().join("-proj").join("sess-1").join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        std::fs::write(tasks.join("abc123.output"), "hi").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", tasks.join("link.output")).unwrap();
        nix::unistd::mkfifo(&tasks.join("fifo.output"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_tasks = outside.path().join("sess-2").join("tasks");
        std::fs::create_dir_all(&outside_tasks).unwrap();
        std::fs::write(outside_tasks.join("abc123.output"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("-linked")).unwrap();

        let open = |session: &str, task: &str| open_task_output(root.path(), session, task);
        let mut text = String::new();
        open("sess-1", "abc123")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "hi");
        assert!(open("sess-1", "missing").is_none());
        assert!(
            open("sess-1", "link").is_none(),
            "symlinks are not followed"
        );
        assert!(
            open("sess-1", "fifo").is_none(),
            "a FIFO is not a regular file"
        );
        assert!(
            open("sess-2", "abc123").is_none(),
            "a symlinked project directory is not followed"
        );
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            open("sess-1", "abc123").is_none(),
            "a writable root is rejected"
        );
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for bad in ["", "../x", "a/b", "..", "a.b"] {
            assert!(open("sess-1", bad).is_none(), "task id {bad:?}");
            assert!(open(bad, "abc123").is_none(), "session id {bad:?}");
        }
    }

    #[test]
    fn read_log_tail_windows_and_partial_lines() {
        let dir = tempfile::tempdir().unwrap();

        let (lines, truncated, exists) =
            read_log_tail(&dir.path().join("missing.log"), 100).unwrap();
        assert!(lines.is_empty() && !truncated && !exists);

        let path = dir.path().join("a.log");
        let mut f = std::fs::File::create(&path).unwrap();
        for i in 0..10 {
            writeln!(f, "line {i}").unwrap();
        }
        drop(f);
        assert_eq!(
            read_log_tail(&path, 3).unwrap(),
            (
                vec!["line 7".to_string(), "line 8".into(), "line 9".into()],
                false,
                true
            )
        );
        assert_eq!(read_log_tail(&path, 999).unwrap().0.len(), 10);

        // (padding past the window, expected first line when truncated)
        let window = WORKER_LOG_MAX_READ_BYTES as usize;
        for (big_len, first) in [(window - 1, Some("first")), (window + 64, None)] {
            let path = dir.path().join(format!("big-{big_len}.log"));
            let mut f = std::fs::File::create(&path).unwrap();
            let big_line = "x".repeat(big_len);
            writeln!(f, "{big_line}").unwrap();
            writeln!(f, "first").unwrap();
            writeln!(f, "second").unwrap();
            drop(f);
            let (lines, truncated, exists) = read_log_tail(&path, 10).unwrap();
            assert!(truncated && exists);
            assert_eq!(lines.last().map(String::as_str), Some("second"));
            assert!(!lines.contains(&big_line));
            if let Some(first) = first {
                assert_eq!(lines.first().map(String::as_str), Some(first));
            }
        }
    }

    #[test]
    fn list_files_sorts_skips_and_caps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("b.rs"), "").unwrap();
        std::fs::write(root.join("a.rs"), "").unwrap();
        std::fs::write(root.join(".hidden"), "").unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub").join("c.rs"), "").unwrap();
        // Dotfiles are skipped at every level.
        std::fs::write(root.join("sub").join(".env"), "").unwrap();
        for skip in [".git", "node_modules", "target"] {
            std::fs::create_dir(root.join(skip)).unwrap();
            std::fs::write(root.join(skip).join("junk"), "").unwrap();
        }

        assert_eq!(
            list_files(root, 5000).unwrap(),
            (vec!["a.rs".into(), "b.rs".into(), "sub/c.rs".into()], false)
        );
        assert_eq!(
            list_files(root, 2).unwrap(),
            (vec!["a.rs".into(), "b.rs".into()], true)
        );
    }

    fn init_repo(root: &std::path::Path) -> git2::Repository {
        let mut init_opts = git2::RepositoryInitOptions::new();
        init_opts.external_template(false);
        git2::Repository::init_opts(root, &init_opts).unwrap()
    }

    fn write_files(root: &std::path::Path, files: &[(&str, &str)]) {
        for (path, contents) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
    }

    /// A repository whose `.gitignore` files hide logs, `generated/` (except
    /// a tracked file) and `ignored_proj/`, with no host excludes in play.
    fn ignore_fixture() -> (tempfile::TempDir, git2::Repository) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = init_repo(root);
        let empty_excludes = root.join(".empty-excludes");
        write_files(
            root,
            &[
                (".empty-excludes", ""),
                (".gitignore", "*.log\ngenerated/\nignored_proj/\n"),
                ("a.log", ""),
                ("b.log", ""),
                ("generated/blob.rs", ""),
                ("generated/schema.rs", ""),
                ("ignored_proj/app.rs", ""),
                ("sub/.gitignore", "local.tmp\n"),
                ("sub/local.tmp", ""),
                ("sub/nested.log", ""),
                ("sub/keep.rs", ""),
                ("src.rs", ""),
            ],
        );
        set_excludes_file(&repo, &empty_excludes);
        let mut index = repo.index().unwrap();
        index
            .add_path(std::path::Path::new("generated/schema.rs"))
            .unwrap();
        index.write().unwrap();
        (dir, repo)
    }

    fn set_excludes_file(repo: &git2::Repository, path: &std::path::Path) {
        repo.config()
            .unwrap()
            .set_str("core.excludesFile", path.to_str().unwrap())
            .unwrap();
    }

    #[test]
    fn list_files_follows_gitignore_and_the_index() {
        let (dir, repo) = ignore_fixture();
        let root = dir.path();
        assert_eq!(
            list_files(root, 5).unwrap(),
            (
                vec![
                    "generated/schema.rs".into(),
                    "src.rs".into(),
                    "sub/keep.rs".into(),
                ],
                false
            )
        );
        assert_eq!(
            list_files(&root.join("sub"), 3).unwrap(),
            (vec!["keep.rs".into()], false)
        );
        assert_eq!(
            list_files(&root.join("ignored_proj"), 3).unwrap(),
            (vec!["app.rs".into()], false)
        );

        // A missing local core.excludesFile must not disable .gitignore filtering.
        set_excludes_file(&repo, &root.join("does-not-exist-excludes"));
        let (files, _) = list_files(root, 10).unwrap();
        assert!(files.contains(&"src.rs".to_string()));
        assert!(!files.contains(&"a.log".to_string()));
    }

    #[test]
    fn a_sandboxed_session_is_listed_without_git_filtering() {
        let (dir, _repo) = ignore_fixture();
        let root = dir.path();
        let (host, _) = list_session_files(root, 20, false).unwrap();
        assert!(!host.contains(&"a.log".to_string()), "{host:?}");
        let (sandboxed, _) = list_session_files(root, 20, true).unwrap();
        assert_eq!(sandboxed, walk_files(root, 20, None).unwrap().0);
        assert!(sandboxed.contains(&"a.log".to_string()));
    }

    #[test]
    fn excludes_file_follows_worktree_config_and_an_empty_value() {
        let (dir, repo) = ignore_fixture();
        let root = dir.path();
        let owner_dir = tempfile::tempdir().unwrap();
        let owner_excludes = owner_dir.path().join("owner-excludes");
        write_files(owner_dir.path(), &[("owner-excludes", "x.txt\n")]);
        write_files(
            root,
            &[
                ("x.txt", ""),
                ("cache/blob", ""),
                ("cache.rules", "cache/\n"),
            ],
        );
        let list = || {
            list_files_with_excludes(root, 20, Some(Some(&owner_excludes)))
                .unwrap()
                .0
        };

        // An empty value turns off the owner's excludes file too.
        repo.config()
            .unwrap()
            .set_str("core.excludesFile", "")
            .unwrap();
        assert!(list().contains(&"x.txt".to_string()));
        repo.config().unwrap().remove("core.excludesFile").unwrap();
        assert!(!list().contains(&"x.txt".to_string()));

        // With worktreeConfig on, config.worktree overrides the common config.
        assert!(list().contains(&"cache/blob".to_string()));
        std::fs::write(
            repo.path().join("config.worktree"),
            format!(
                "[core]\n\texcludesFile = {}\n",
                root.join("cache.rules").display()
            ),
        )
        .unwrap();
        assert!(list().contains(&"cache/blob".to_string()));
        repo.config()
            .unwrap()
            .set_bool("extensions.worktreeConfig", true)
            .unwrap();
        assert!(!list().contains(&"cache/blob".to_string()));

        let later_empty = LocalGitConfig::parse("[core]\nexcludesFile = a\nexcludesFile =\n");
        assert!(matches!(later_empty.excludes_file, ExcludesFile::Disabled));
    }

    #[test]
    fn a_tracked_submodule_uses_its_own_index_and_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = init_repo(root);
        let owner_excludes = root.join(".owner-excludes");
        write_files(
            root,
            &[
                (".owner-excludes", ""),
                (".gitignore", "vendor/\n"),
                ("vendor/other.rs", ""),
                ("vendor/lib/.gitignore", "*.tmp\nforced.txt\n"),
                ("vendor/lib/forced.txt", ""),
                ("vendor/lib/junk.tmp", ""),
                ("vendor/lib/keep.rs", ""),
            ],
        );
        let submodule = init_repo(&root.join("vendor/lib"));
        let mut sub_index = submodule.index().unwrap();
        sub_index
            .add_path(std::path::Path::new("forced.txt"))
            .unwrap();
        sub_index.write().unwrap();
        let path = b"vendor/lib".to_vec();
        let mut index = repo.index().unwrap();
        index
            .add(&git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: GITLINK_MODE,
                uid: 0,
                gid: 0,
                file_size: 0,
                id: git2::Oid::from_str("0123456789abcdef0123456789abcdef01234567").unwrap(),
                flags: 10,
                flags_extended: 0,
                path,
            })
            .unwrap();
        index.write().unwrap();

        let (files, _) = list_files_with_excludes(root, 10, Some(Some(&owner_excludes))).unwrap();
        assert_eq!(files, ["vendor/lib/forced.txt", "vendor/lib/keep.rs"]);
    }

    #[test]
    fn listing_past_its_budget_drops_git_filtering_entirely() {
        let (dir, _repo) = ignore_fixture();
        let root = dir.path();
        let (filtered, _) = list_files_with_excludes(root, 20, Some(None)).unwrap();
        assert_eq!(filtered.len(), 3, "{filtered:?}");
        assert_eq!(walk_files(root, 20, None).unwrap().0.len(), 9);
        let limited = |rules, bytes, checks| {
            let sources = IgnoreSources {
                owner_excludes_override: Some(None),
                budget: SharedBudget::limited(rules, bytes, checks),
            };
            walk_files(root, 20, Some(&sources))
        };
        // Four rules: three in the root `.gitignore`, one in `sub/.gitignore`,
        // which is only read part way through the walk.
        assert_eq!(
            limited(4, 1 << 20, usize::MAX),
            Some((filtered.clone(), false))
        );
        assert_eq!(limited(3, 1 << 20, usize::MAX), None);
        // 4,288 bytes for the rules (64 a character, 2 KiB a wildcard), each
        // rule's DFA cache, and 28 of tracked paths (`generated` and
        // `generated/schema.rs`).
        let bytes = 4288 + 4 * MAX_RULE_CACHE_BYTES + 28;
        assert_eq!(
            limited(4, bytes, usize::MAX),
            Some((filtered.clone(), false))
        );
        assert_eq!(limited(4, bytes - 1, usize::MAX), None);
        // Every rule checked counts, for ignored candidates too.
        assert_eq!(limited(4, 1 << 20, 10), None);

        // Each parent directory's bytes count, so a deep path cannot grow them
        // quadratically.
        let budget = SharedBudget::limited(0, 64 * 1024, 0);
        let deep = "d/".repeat(300) + "f";
        let index_dir = tempfile::tempdir().unwrap();
        let index_path = index_dir.path().join("index");
        let mut index = git2::Index::open(&index_path).unwrap();
        let blob = git2::Oid::from_str("0123456789abcdef0123456789abcdef01234567").unwrap();
        index
            .add(&git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                file_size: 0,
                id: blob,
                flags: 601,
                flags_extended: 0,
                path: deep.into_bytes(),
            })
            .unwrap();
        index.write().unwrap();
        assert!(load_tracked_paths(&index_path, 20, false, &budget).is_none());
        assert!(budget.exhausted());
    }

    #[cfg(unix)]
    #[test]
    fn list_files_skips_worktree_gitignore_symlinks_and_fifo_ignore_files() {
        let repo_dir = tempfile::tempdir().unwrap();
        let repo_root = repo_dir.path();
        init_repo(repo_root);
        std::fs::write(repo_root.join("keep.rs"), "").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_ignore = outside.path().join("outside-ignore");
        std::fs::write(&outside_ignore, "keep.rs\n").unwrap();

        // Git never follows a worktree .gitignore symlink.
        std::fs::write(repo_root.join("rules.txt"), "keep.rs\n").unwrap();
        let in_tree = vec!["keep.rs".to_string(), "rules.txt".to_string()];
        for target in [outside_ignore.as_path(), std::path::Path::new("rules.txt")] {
            std::os::unix::fs::symlink(target, repo_root.join(".gitignore")).unwrap();
            let (files, _) = list_files_with_excludes(repo_root, 10, Some(None)).unwrap();
            assert_eq!(files, in_tree);
            std::fs::remove_file(repo_root.join(".gitignore")).unwrap();
        }

        // FIFO Git config and ignore files must not block listing.
        let config = repo_root.join(".git").join("config");
        let info_exclude = repo_root.join(".git").join("info").join("exclude");
        std::fs::create_dir_all(info_exclude.parent().unwrap()).unwrap();
        for path in [&config, &info_exclude] {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                result => result.unwrap(),
            }
        }
        for fifo in [&config, &repo_root.join(".gitignore"), &info_exclude] {
            nix::unistd::mkfifo(fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        }
        let (files, _) = list_files_with_excludes(repo_root, 10, Some(None)).unwrap();
        assert_eq!(files, in_tree);
    }

    #[test]
    fn ignore_globs_follow_git_wildmatch() {
        // (pattern, core.ignorecase, path, matches)
        let cases = [
            ("*.[[:digit:]]", false, "trace.1", true),
            ("*.[[:digit:]]", false, "trace.x", false),
            ("[[:bogus:]]", false, "a", false),
            ("a[", false, "a[", false),
            ("a**b", false, "a/x/b", false),
            ("a**b", false, "axxb", true),
            ("a/**/b", false, "a/x/y/b", true),
            ("*.log", false, "A.LOG", false),
            ("*.log", true, "A.LOG", true),
            ("[a-c]", false, "b", true),
            ("[!a]", false, "/", false),
            ("[[:a]", false, ":", true),
            ("[[:a]", false, "b", false),
            // Git matches bytes: `?` is one byte, and `é` takes two.
            ("?.txt", false, "é.txt", false),
            ("??.txt", false, "é.txt", true),
            ("*.LOG", true, "É.log", true),
        ];
        let compiled =
            |pattern: &str, ignore_case| match glob_to_regex(pattern.as_bytes(), ignore_case) {
                Glob::Regex(regex) => Some(regex),
                Glob::Never | Glob::TooBig => None,
            };
        for (pattern, ignore_case, path, matches) in cases {
            let hit = compiled(pattern, ignore_case).is_some_and(|re| re.is_match(path.as_bytes()));
            assert_eq!(hit, matches, "{pattern} against {path}");
        }
        let config = LocalGitConfig::parse("[core]\n\tignorecase = true\n");
        assert!(config.ignore_case);

        // Each `[:` reuses the `]` found for the one before it. Searching
        // again from every one would take minutes here.
        let pattern = format!("[{}x]", "[:".repeat(100_000));
        let class = compiled(&pattern, false).unwrap();
        assert!(class.is_match(b":") && !class.is_match(b"y"));

        // A rule whose regex would be too big ends Git filtering rather than
        // being dropped, and the budget charges compiled size, not text.
        let huge = "?".repeat(200_000);
        assert!(matches!(
            glob_to_regex(huge.as_bytes(), false),
            Glob::TooBig
        ));
        let budget = SharedBudget::default();
        assert!(
            parse_ignore_rules(format!("*.log\n{huge}\n").as_bytes(), false, &budget).is_empty()
        );
        assert!(budget.exhausted());
        let budget = SharedBudget::limited(100, 1024 * 1024, usize::MAX);
        let many = format!("{}\n", "?".repeat(100)).repeat(100);
        assert!(parse_ignore_rules(many.as_bytes(), false, &budget).is_empty());
        assert!(budget.exhausted(), "100 rules of 100 wildcards pass 1 MiB");
    }

    fn index_entries(index_path: &std::path::Path) -> Vec<(u32, String)> {
        let bytes = std::fs::read(index_path).unwrap();
        let mut seen = Vec::new();
        for_each_index_entry(&bytes, 20, &mut |mode, path| {
            seen.push((mode, String::from_utf8(path.to_vec()).unwrap()));
            Some(())
        })
        .unwrap();
        seen
    }

    #[test]
    fn the_index_reader_matches_libgit2_for_every_version() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("index");
        let mut index = git2::Index::open(&index_path).unwrap();
        let id = git2::Oid::from_str("0123456789abcdef0123456789abcdef01234567").unwrap();
        let paths = [
            ("a.rs", 0o100644),
            ("src/deep/name_that_is_longer.rs", 0o100755),
            ("src/deep/name_that_is_longest.rs", 0o120000),
            ("vendor/lib", GITLINK_MODE),
        ];
        for (path, mode) in paths {
            let path = path.as_bytes().to_vec();
            index
                .add(&git2::IndexEntry {
                    ctime: git2::IndexTime::new(0, 0),
                    mtime: git2::IndexTime::new(0, 0),
                    dev: 0,
                    ino: 0,
                    mode,
                    uid: 0,
                    gid: 0,
                    file_size: 0,
                    id,
                    flags: path.len() as u16,
                    flags_extended: 0,
                    path,
                })
                .unwrap();
        }
        for version in [2, 3, 4] {
            index.set_version(version).unwrap();
            index.write().unwrap();
            let expected: Vec<_> = git2::Index::open(&index_path)
                .unwrap()
                .iter()
                .map(|entry| (entry.mode, String::from_utf8(entry.path).unwrap()))
                .collect();
            assert_eq!(expected.len(), paths.len());
            assert_eq!(index_entries(&index_path), expected, "version {version}");
        }

        // A header that claims more entries than the file can hold is refused
        // before anything is read.
        let mut forged = b"DIRC".to_vec();
        forged.extend_from_slice(&2u32.to_be_bytes());
        forged.extend_from_slice(&u32::MAX.to_be_bytes());
        forged.extend_from_slice(&[0; 128]);
        assert!(for_each_index_entry(&forged, 20, &mut |_, _| Some(())).is_none());

        // A split index names entries kept in a shared index (`link`), which
        // this reader cannot apply, so it gives up. Optional extensions pass.
        let written = std::fs::read(&index_path).unwrap();
        let with_extension = |signature: &[u8]| {
            let (body, checksum) = written.split_at(written.len() - 20);
            let mut bytes = body.to_vec();
            bytes.extend_from_slice(signature);
            bytes.extend_from_slice(&0u32.to_be_bytes());
            bytes.extend_from_slice(checksum);
            for_each_index_entry(&bytes, 20, &mut |_, _| Some(()))
        };
        assert!(with_extension(b"link").is_none());
        assert!(with_extension(b"TREE").is_some());
    }

    fn add_index_entry(repo: &git2::Repository, path: &[u8]) {
        let mut index = repo.index().unwrap();
        index
            .add(&git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                file_size: 0,
                id: repo.blob(b"").unwrap(),
                flags: path.len() as u16,
                flags_extended: 0,
                path: path.to_vec(),
            })
            .unwrap();
        index.write().unwrap();
    }

    #[test]
    fn tracked_paths_keep_their_bytes_and_follow_core_ignorecase() {
        // A case-only rename on a case-insensitive worktree keeps the file tracked.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = init_repo(root);
        repo.config()
            .unwrap()
            .set_bool("core.ignorecase", true)
            .unwrap();
        write_files(
            root,
            &[(".gitignore", "generated/\n"), ("generated/schema.rs", "")],
        );
        add_index_entry(&repo, b"Generated/Schema.rs");
        let (files, _) = list_files_with_excludes(root, 10, Some(None)).unwrap();
        assert_eq!(files, ["generated/schema.rs"]);

        // An oversized child ignore file ends Git filtering for the listing,
        // rather than dropping the negation it may hold.
        let (dir, _repo) = ignore_fixture();
        let huge = format!("!nested.log\n{}", "#\n".repeat(600_000));
        write_files(dir.path(), &[("sub/.gitignore", huge.as_str())]);
        let (files, _) = list_files_with_excludes(dir.path(), 20, Some(None)).unwrap();
        assert_eq!(files, walk_files(dir.path(), 20, None).unwrap().0);
    }

    // APFS refuses names that are not UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_tracked_name_that_is_not_utf8_stays_listed() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = init_repo(root);
        write_files(root, &[(".gitignore", "ignored/\n")]);
        std::fs::create_dir(root.join("ignored")).unwrap();
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.rs");
        std::fs::write(root.join("ignored").join(name), "").unwrap();
        add_index_entry(&repo, b"ignored/caf\xe9.rs");
        let (files, _) = list_files_with_excludes(root, 10, Some(None)).unwrap();
        assert_eq!(files, ["ignored/caf\u{FFFD}.rs"]);
    }

    #[tokio::test]
    async fn import_discovery_refuses_cityhall_and_read_only_before_listing() {
        for cityhall in [false, true] {
            for agent in ["claude", "codex"] {
                let state = crate::server::test_support::build_test_app_state_configured(
                    Vec::new(),
                    |state| {
                        state.cityhall_mode = cityhall;
                        state.read_only = !cityhall;
                    },
                );
                let response = list_importable_sessions(
                    State(state),
                    axum::extract::Query(ImportableSessionsQuery {
                        agent: agent.into(),
                        profile: Some("missing-profile".into()),
                    }),
                )
                .await
                .into_response();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    body["error"],
                    if cityhall {
                        "cityhall_mode"
                    } else {
                        "read_only"
                    },
                );
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn importable_sessions_lists_the_selected_profile_and_never_launches_a_denied_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ran = tmp.path().join("ran");
        let pi_acp = bin.join("pi-acp");
        std::fs::write(
            &pi_acp,
            format!(
                r#"#!/bin/sh
touch '{}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"list":{{}}}}}}}}}}\n' "$id" ;;
    *'"method":"session/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessions":[{{"sessionId":"s","cwd":"%s"}}]}}}}\n' "$id" "$PI_CODING_AGENT_DIR" ;;
  esac
done
"#,
                ran.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(
            &pi_acp,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        // aoe runs its pinned pi-acp only from its own install or the prebuilt dir.
        let _env = crate::session::test_support::isolate_home(tmp.path())
            .and_set("PATH", path)
            .and_set("AOE_ACP_ADAPTERS_DIR", &bin);
        for name in ["a", "b"] {
            let profile: crate::session::config::profile_config::ProfileConfig = toml::from_str(
                &format!(r#"environment = ["PI_CODING_AGENT_DIR=/stores/{name}"]"#),
            )
            .unwrap();
            crate::session::config::profile_config::save_profile_config(name, &profile).unwrap();
        }

        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let get = |profile: Option<&str>| {
            let q = ImportableSessionsQuery {
                agent: "pi".into(),
                profile: profile.map(str::to_owned),
            };
            let state = state.clone();
            async move {
                let resp = list_importable_sessions(State(state), axum::extract::Query(q))
                    .await
                    .into_response();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                (status, body)
            }
        };
        for name in ["a", "b"] {
            let (status, body) = get(Some(name)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["sessions"][0]["cwd"], format!("/stores/{name}"));
        }
        let served_profile = state.served_profile().to_string();
        state.rename_served_profile(&served_profile, "b");
        for profile in [None, Some("")] {
            let (status, body) = get(profile).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["sessions"][0]["cwd"], "/stores/b");
        }
        state.rename_served_profile("b", "a");
        let (status, body) = get(None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessions"][0]["cwd"], "/stores/a");
        let (status, body) = get(Some("missing")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "profile_not_found");

        crate::session::config::update_config(|c| {
            c.acp.restrict_agents = true;
            c.acp.allowed_agents = vec!["claude".to_string()];
        })
        .unwrap();
        std::fs::remove_file(&ran).unwrap();
        let (status, body) = get(Some("a")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "agent_not_allowed");
        assert!(!ran.exists(), "a denied adapter must not be spawned");
    }

    /// A rows page that opens on a new agent message marks it, from the
    /// events just below the page.
    #[tokio::test]
    async fn acp_replay_view_rows_marks_a_message_that_continues_the_previous_page() {
        let chunk = |text: &str, message_id: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: Some(message_id.into()),
        };
        let prompt = || Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "status".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        // More invisible events between the messages than a fixed lookback
        // would have read, within the test store's retention.
        let thoughts = || std::iter::repeat_n(Event::ThinkingStarted, 70);
        // (events before the page, page events, message_start per page row)
        let cases: [(Vec<Event>, Vec<Event>, Vec<bool>); 6] = [
            (
                vec![prompt(), chunk("for #4656.", "m-a")],
                vec![chunk("", "m-b"), chunk("The waiter has the lock.", "m-b")],
                vec![true, false],
            ),
            (
                std::iter::once(prompt())
                    .chain([chunk("for #4656.", "m-a")])
                    .chain(thoughts())
                    .collect(),
                vec![chunk("", "m-b"), chunk("The waiter has the lock.", "m-b")],
                vec![true, false],
            ),
            (
                std::iter::once(prompt())
                    .chain([chunk("Still ", "m-a")])
                    .chain(thoughts())
                    .collect(),
                vec![chunk("going.", "m-a")],
                vec![false],
            ),
            (
                vec![chunk("earlier turn", "m-a"), prompt()],
                vec![chunk("", "m-b"), chunk("New turn.", "m-b")],
                vec![false, false],
            ),
            (
                vec![chunk("earlier message", "m-a")],
                vec![
                    Event::AgentMessageChunk {
                        text: "id-less prefix".into(),
                        message_id: None,
                    },
                    chunk("new message", "m-b"),
                ],
                vec![false, true],
            ),
            (
                vec![chunk("earlier turn", "m-a")],
                vec![prompt(), chunk("new turn", "m-b")],
                vec![false],
            ),
        ];
        for (before, page, expected) in cases {
            let inst = crate::session::Instance::new("t", "/tmp");
            let id = inst.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            let since = before.len() as u64;
            for (i, ev) in before.iter().chain(&page).enumerate() {
                state
                    .acp_event_store
                    .record(
                        &id,
                        i as u64 + 1,
                        ev,
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .expect("record");
            }
            let q = ReplayQuery {
                since,
                limit: None,
                before: None,
                view: Some("rows".into()),
                history_identity: None,
                handoffs: None,
            };
            let resp = acp_replay(State(state), Path(id), axum::extract::Query(q))
                .await
                .into_response();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let rows = serde_json::from_slice::<ReplayResponse>(&bytes)
                .unwrap()
                .rows
                .expect("rows present");
            let starts: Vec<bool> = rows
                .iter()
                .filter(|r| r.kind == crate::acp::transcript::TranscriptRowKind::Message)
                .map(|r| r.message_start)
                .collect();
            assert_eq!(starts, expected, "{} events before the page", before.len());
        }
    }

    use crate::acp::state::test_support::prompt;
    use crate::acp::transcript::{TranscriptModel, TranscriptRow};

    fn agent_message(text: &str, id: Option<&str>) -> Event {
        Event::AgentMessageChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        }
    }

    fn numbered(log: Vec<Event>) -> Vec<(u64, Event)> {
        (1..).zip(log).collect()
    }

    fn state_with_log(log: &[(u64, Event)]) -> (Arc<AppState>, String) {
        state_with_capped_log(log, 0)
    }

    /// With a cap, the store keeps no transcript grouping.
    fn state_with_capped_log(log: &[(u64, Event)], max_events: usize) -> (Arc<AppState>, String) {
        let inst = crate::session::Instance::new("t", "/tmp");
        let id = inst.id.clone();
        let store = Arc::new(
            crate::acp::event_store::EventStore::temporary_for_test(max_events)
                .expect("event store"),
        );
        let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
            vec![inst],
            Vec::new(),
            Vec::new(),
            None,
            Some(store),
            |_| {},
            |s| s,
        );
        for (seq, event) in log {
            state
                .acp_event_store
                .record(
                    &id,
                    *seq,
                    event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .expect("record");
        }
        (state, id)
    }

    fn folded(log: &[(u64, Event)]) -> TranscriptModel {
        let mut model = TranscriptModel::new();
        for (seq, event) in log {
            model.apply_event(*seq, event);
        }
        model
    }

    #[derive(Debug, Clone, Copy)]
    enum Cursor {
        Since(u64),
        Before(u64),
    }

    async fn rows_page(
        state: &Arc<AppState>,
        id: &str,
        cursor: Cursor,
        limit: Option<u64>,
    ) -> Vec<TranscriptRow> {
        let (since, before) = match cursor {
            Cursor::Since(since) => (since, None),
            Cursor::Before(before) => (0, Some(before)),
        };
        let q = ReplayQuery {
            since,
            limit,
            before,
            view: Some("rows".into()),
            history_identity: None,
            handoffs: None,
        };
        let resp = acp_replay(
            State(Arc::clone(state)),
            Path(id.to_string()),
            axum::extract::Query(q),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK, "{cursor:?} limit {limit:?}");
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 24)
            .await
            .unwrap();
        serde_json::from_slice::<ReplayResponse>(&bytes)
            .unwrap()
            .rows
            .expect("rows present")
    }

    async fn rows_page_and_rows_read(
        state: &Arc<AppState>,
        id: &str,
        cursor: Cursor,
        limit: Option<u64>,
    ) -> (Vec<TranscriptRow>, u64) {
        let before = state.acp_event_store.rows_read();
        let rows = rows_page(state, id, cursor, limit).await;
        (rows, state.acp_event_store.rows_read() - before)
    }

    fn assert_follows_fold(rows: &[TranscriptRow], fold: &TranscriptModel, context: &str) {
        for row in rows {
            let want = fold
                .rows()
                .iter()
                .find(|r| r.id == row.id)
                .unwrap_or_else(|| panic!("{context}: the fold has no row {}", row.id));
            assert_eq!(
                (&row.group_id, row.message_start, row.unprompted_turn),
                (&want.group_id, want.message_start, want.unprompted_turn),
                "{context}: {}",
                row.id
            );
        }
    }

    #[tokio::test]
    async fn a_failed_handoff_does_not_end_the_run_a_page_continues() {
        use crate::acp::state::test_support::handoff_failed;
        let thought = |text: &str| Event::AgentThoughtChunk {
            text: text.into(),
            message_id: None,
        };
        for [one, two] in [
            [agent_message("one ", None), agent_message("two", None)],
            [thought("one "), thought("two")],
        ] {
            let log = numbered(vec![prompt("lost"), one, handoff_failed(1), two]);
            let fold = folded(&log);
            let (state, id) = state_with_capped_log(&log, 100);
            for (cursor, limit) in [
                // The first two pages start with the failure, the last with the chunk after it.
                (Cursor::Since(2), None),
                (Cursor::Before(5), Some(2)),
                (Cursor::Since(3), None),
            ] {
                let rows = rows_page(&state, &id, cursor, limit).await;
                assert_eq!(rows.len(), 1, "{cursor:?}");
                assert_follows_fold(&rows, &fold, &format!("{:?} {cursor:?}", log[1].1));
            }
        }
    }

    #[tokio::test]
    async fn a_rows_page_reads_the_same_rows_whatever_the_length_of_the_run_it_continues() {
        let mut reads = Vec::new();
        for run_length in [50u64, 5000] {
            let log = numbered(
                std::iter::once(prompt("go"))
                    .chain((0..run_length).map(|_| agent_message("x", None)))
                    .collect(),
            );
            let head = log.len() as u64;
            let fold = folded(&log);
            let (state, id) = state_with_log(&log);
            let mut run_reads = Vec::new();
            for distance_from_end in [0, 20] {
                let first_seq = head - distance_from_end;
                for cursor in [Cursor::Since(first_seq - 1), Cursor::Before(first_seq + 1)] {
                    let (rows, read) = rows_page_and_rows_read(&state, &id, cursor, Some(1)).await;
                    assert_eq!(
                        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                        [format!("msg-{first_seq}")],
                        "run {run_length}: {cursor:?}"
                    );
                    assert_follows_fold(&rows, &fold, &format!("run {run_length}: {cursor:?}"));
                    run_reads.push((distance_from_end, format!("{cursor:?}"), read));
                }
            }
            reads.push(run_reads);
        }
        assert_eq!(reads[0].len(), 4);
        for (short, long) in reads[0].iter().zip(&reads[1]) {
            assert_eq!(
                short.2, long.2,
                "rows read at {} from the end of the run, {}: 50 chunks vs 5000",
                short.0, short.1
            );
        }
    }

    #[tokio::test]
    async fn a_rows_page_labels_its_prompts_as_the_whole_log_does() {
        use crate::acp::state::{PromptHandoffFailure, PromptHandoffOutcome};
        let sent = |id: &str| {
            let mut event = prompt(id);
            if let Event::UserPromptSent { prompt_id, .. } = &mut event {
                *prompt_id = Some(id.into());
            }
            event
        };
        let failed = |id: &str, attempt| Event::PromptHandoffFailed {
            row_id: id.into(),
            failure: PromptHandoffFailure {
                outcome: PromptHandoffOutcome::Refused,
                reason: "worker gone".into(),
                attempt,
            },
        };
        let mut edited = sent("retried");
        if let Event::UserPromptSent { text, .. } = &mut edited {
            *text = "edited before the retry".into();
        }
        let log = numbered(vec![
            sent("retried"),
            failed("retried", 1),
            edited,
            sent("lost"),
            agent_message("x", None),
            failed("lost", 4),
            sent("delivered"),
            // Its first write was refused.
            failed("retried", 1),
        ]);
        let fold = folded(&log);
        let labelled = |rows: &[TranscriptRow]| {
            let labelled = rows.iter().filter(|r| r.handoff_failure.is_some());
            labelled.map(|r| r.id.clone()).collect::<Vec<_>>()
        };
        assert_eq!(labelled(fold.rows()), ["lost"]);
        let (state, id) = state_with_log(&log);
        for limit in 1..=3 {
            for seq in 0..log.len() as u64 {
                for cursor in [Cursor::Since(seq), Cursor::Before(seq + 2)] {
                    let rows = rows_page(&state, &id, cursor, Some(limit)).await;
                    let has_lost = rows.iter().any(|r| r.id == "lost");
                    let want: &[&str] = if has_lost { &["lost"] } else { &[] };
                    assert_eq!(labelled(&rows), want, "{cursor:?} limit {limit}");
                    for row in &rows {
                        let same = |r: &&TranscriptRow| r.id == row.id;
                        let whole = fold.rows().iter().find(same).unwrap();
                        assert_eq!((&row.text, row.prompt_seq), (&whole.text, whole.prompt_seq));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn acp_replay_view_rows_matches_frames_pagination() {
        use crate::acp::transcript::TranscriptRowKind;

        let inst = crate::session::Instance::new("t", "/tmp");
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let events = [
            Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                text: "hello".into(),
                attachments: Vec::new(),
                prompt_id: None,
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
            Event::AgentMessageChunk {
                text: "hi".into(),
                message_id: None,
            },
            Event::AgentMessageChunk {
                text: " there".into(),
                message_id: None,
            },
            Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            },
        ];
        for (i, ev) in events.iter().enumerate() {
            state
                .acp_event_store
                .record(
                    &id,
                    i as u64 + 1,
                    ev,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .expect("record");
        }

        let read = |view: Option<&str>| {
            let state = Arc::clone(&state);
            let id = id.clone();
            let q = ReplayQuery {
                since: 0,
                limit: Some(2),
                before: None,
                view: view.map(str::to_string),
                history_identity: None,
                handoffs: None,
            };
            async move {
                let resp = acp_replay(State(state), Path(id), axum::extract::Query(q))
                    .await
                    .into_response();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                serde_json::from_slice::<ReplayResponse>(&bytes).unwrap()
            }
        };

        let frames_resp = read(None).await;
        assert_eq!(frames_resp.frames.len(), 2);
        assert!(frames_resp.rows.is_none());
        assert!(frames_resp.has_more);

        let rows_resp = read(Some("rows")).await;
        assert!(rows_resp.frames.is_empty());
        assert_eq!(
            rows_resp
                .rows
                .as_ref()
                .expect("rows present")
                .iter()
                .map(|r| r.kind)
                .collect::<Vec<_>>(),
            vec![TranscriptRowKind::UserPrompt, TranscriptRowKind::Message]
        );
        assert_eq!(rows_resp.next_cursor, frames_resp.next_cursor);
        assert_eq!(rows_resp.has_more, frames_resp.has_more);
        assert_eq!(rows_resp.highest_seq, frames_resp.highest_seq);
        assert_eq!(rows_resp.lowest_seq, frames_resp.lowest_seq);
        assert_eq!(rows_resp.lost, frames_resp.lost);
    }

    #[tokio::test]
    async fn acp_replay_reports_lost_only_for_an_evicted_cursor() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        for seq in 5..=8 {
            state
                .acp_event_store
                .record(
                    "s-1",
                    seq,
                    &Event::ThinkingStarted,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        // (since, lost): below lowest-1, at the edges; a cursor past the head is not lost.
        for (since, lost) in [
            (3, true),
            (4, false),
            (8, false),
            (9, false),
            (u64::MAX, false),
        ] {
            let q = ReplayQuery {
                since,
                limit: None,
                before: None,
                view: None,
                history_identity: None,
                handoffs: None,
            };
            let resp = acp_replay(
                State(Arc::clone(&state)),
                Path("s-1".to_string()),
                axum::extract::Query(q),
            )
            .await
            .into_response();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let body = serde_json::from_slice::<ReplayResponse>(&bytes).unwrap();
            assert_eq!(body.lost, lost, "since {since}");
        }
    }

    #[tokio::test]
    async fn acp_replay_fails_when_the_event_table_cannot_be_read() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        state
            .acp_event_store
            .record(
                "s-1",
                1,
                &Event::ThinkingStarted,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        state.acp_event_store.test_set_unavailable(true);
        let q = ReplayQuery {
            since: 0,
            limit: None,
            before: None,
            view: None,
            history_identity: None,
            handoffs: None,
        };
        let resp = acp_replay(
            State(Arc::clone(&state)),
            Path("s-1".to_string()),
            axum::extract::Query(q),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn a_rows_page_fails_when_the_handoffs_after_it_cannot_be_read() {
        let (state, id) = state_with_log(&numbered(vec![prompt("a"), prompt("b")]));
        state.acp_event_store.test_fail_handoff_reads();
        for (limit, status) in [
            (1, StatusCode::INTERNAL_SERVER_ERROR),
            // Nothing comes after the last page, so it needs no such read.
            (2, StatusCode::OK),
        ] {
            let q = ReplayQuery {
                since: 0,
                limit: Some(limit),
                before: None,
                view: Some("rows".into()),
                history_identity: None,
                handoffs: None,
            };
            let resp = acp_replay(
                State(Arc::clone(&state)),
                Path(id.clone()),
                axum::extract::Query(q),
            )
            .await
            .into_response();
            assert_eq!(resp.status(), status, "limit {limit}");
        }
    }

    #[tokio::test]
    async fn raw_frames_carry_failed_handoffs_only_when_asked() {
        use crate::acp::state::test_support::handoff_failed;
        let (state, id) =
            state_with_log(&numbered(vec![prompt("a"), handoff_failed(1), prompt("b")]));
        for view in [None, Some("retained")] {
            for (handoffs, want) in [(None, vec![1, 3]), (Some(1), vec![1, 2, 3])] {
                let q = ReplayQuery {
                    view: view.map(Into::into),
                    handoffs,
                    ..Default::default()
                };
                let resp = acp_replay(
                    State(Arc::clone(&state)),
                    Path(id.clone()),
                    axum::extract::Query(q),
                )
                .await
                .into_response();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let page: ReplayResponse = serde_json::from_slice(&bytes).unwrap();
                let seqs: Vec<_> = page.frames.iter().map(|f| f.seq).collect();
                assert_eq!(seqs, want, "{view:?} {handoffs:?}");
                assert_eq!((page.highest_seq, page.next_cursor), (3, Some(3)));
            }
        }
    }

    #[tokio::test]
    async fn acp_replay_fails_when_the_replay_floor_cannot_be_read() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        state
            .acp_event_store
            .record(
                "s-1",
                1,
                &Event::ThinkingStarted,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        state.acp_event_store.test_fail_floor_reads();
        let q = ReplayQuery {
            since: 0,
            limit: None,
            before: None,
            view: None,
            history_identity: None,
            handoffs: None,
        };
        let resp = acp_replay(
            State(Arc::clone(&state)),
            Path("s-1".to_string()),
            axum::extract::Query(q),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
