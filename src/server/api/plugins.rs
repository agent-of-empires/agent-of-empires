//! Plugin management REST API, source authorization and lifecycle jobs.
//! Host configuration reads run on blocking workers.
//!
//! The enable/disable toggle is a mutation that runs on the host, so it
//! requires read-write mode AND an elevated session when login is enabled,
//! mirroring the requires-elevation settings fields.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::plugin_files::{page_files_address, page_files_source, PAGE_FILES_PREFIX};
use super::{api_error, api_error_with_code_header, AppState};
use crate::daemon::{
    ApplyUpdateBody, InstallPreviewBody, PluginJob, PluginJobAccepted, PluginJobKind, PluginJobLog,
    PluginJobResponse, PluginJobStatus, PluginPageTerminal, PluginPageTerminalBody,
    StartInstallBody,
};
use crate::plugin;
use crate::plugin::install::OperationLog;
use crate::plugin::worker_requests::{WorkerRef, WorkerRequestError};
use crate::server::auth::{handler_elevated, AuthenticatedBrowserSession};
use crate::server::principal::{authorize, Capability, Principal};

const CAP_COMPOSER_READ: &str = "composer.read";
const CAP_SESSION_READ: &str = "session.read";

/// Apply mutation restrictions before resolving the authenticated principal.
pub(super) async fn mutation_gate(
    state: &AppState,
    session: Option<&AuthenticatedBrowserSession>,
    local: Option<&Principal>,
) -> Result<(), Response> {
    if state.read_only {
        return Err(super::read_only_response());
    }
    // Host-side plugin changes remain forbidden in CityHall mode.
    if let Some(resp) = super::cityhall_block(state) {
        return Err(resp);
    }
    if !handler_elevated(state, session, authorize(local, Capability::SkipElevation)).await {
        return Err(super::api_error_with_code_header(
            crate::daemon::ApiErrorCode::ElevationRequired,
            "Re-enter the passphrase to continue",
        ));
    }
    Ok(())
}

fn source_gate(source: &str, dev: bool, principal: Option<&Principal>) -> Result<(), Response> {
    let source = plugin::source::PluginSource::parse(source)
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, "invalid_source", e.to_string()))?;
    match source {
        plugin::source::PluginSource::Local(path) => {
            if !authorize(principal, Capability::LocalPluginSource) {
                return Err(super::api_error_with_code_header(
                    crate::daemon::ApiErrorCode::LocalPluginSourceRequired,
                    "Local plugin directories require a verified local Unix socket peer",
                ));
            }
            if !path.is_absolute() {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_source",
                    "Local plugin source must be an absolute path on the Daemon host",
                ));
            }
        }
        plugin::source::PluginSource::Github { .. } if dev => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_source",
                "--dev requires a local plugin directory",
            ));
        }
        _ => {}
    }
    Ok(())
}

async fn update_source_gate(id: &str, principal: Option<&Principal>) -> Result<(), Response> {
    let Ok(Ok(config)) = tokio::task::spawn_blocking(crate::session::Config::load).await else {
        return Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config_error",
            "Cannot read plugin configuration",
        ));
    };
    if let Some(entry) = config.plugins.get(id) {
        if let Some(source) = &entry.source {
            source_gate(source, entry.dev, principal)?;
        }
    }
    Ok(())
}

/// `GET /api/plugins`: every known plugin plus load errors.
pub async fn list_plugins(State(state): State<std::sync::Arc<AppState>>) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let lock = match tokio::task::spawn_blocking(plugin::lockfile::Lockfile::load).await {
        Ok(Ok(lock)) => lock,
        // The list still works without it; an update check reports the error.
        _ => Default::default(),
    };
    let registry = plugin::registry();
    let plugins: Vec<_> = registry
        .all()
        .iter()
        .map(|p| p.locked_view(&lock))
        .collect();
    Json(json!({
        "plugins": plugins,
        "load_errors": registry.load_errors(),
    }))
    .into_response()
}

/// Resolve a declared plugin file (`icon_asset`, page `entry`) against its
/// install directory, refusing anything that fails `shape_ok` or lands outside
/// it. Both `dir` and the joined path are canonicalized so a symlink or `..`
/// segment cannot escape.
fn resolve_plugin_file(
    dir: &std::path::Path,
    rel: &str,
    shape_ok: fn(&str) -> bool,
) -> Option<PathBuf> {
    if !shape_ok(rel) {
        return None;
    }
    let root = dir.canonicalize().ok()?;
    let target = root.join(rel).canonicalize().ok()?;
    target.starts_with(&root).then_some(target)
}

fn content_type_for_icon(path: &std::path::Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    }
}

/// `GET /plugin-icons/{id}`: stream an installed plugin's `icon_asset`
/// from its install directory. The manifest path is re-validated and
/// re-joined against the plugin's own directory rather than trusted from a cached URL. A builtin
/// (no install directory) or a plugin with no `icon_asset` 404s.
pub async fn serve_plugin_icon(
    State(state): State<std::sync::Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let registry = plugin::registry();
    let Some(plugin) = registry.all().iter().find(|p| p.id() == id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Some(dir), Some(rel)) = (plugin.dir.clone(), plugin.manifest.icon_asset.clone()) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let resolved = tokio::task::spawn_blocking(move || {
        resolve_plugin_file(&dir, &rel, aoe_plugin_api::screenshot_path_ok)
    })
    .await;
    let path = match resolved {
        Ok(Some(p)) => p,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };

    let Some(content_type) = content_type_for_icon(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (axum::http::header::CACHE_CONTROL, "private, max-age=3600"),
        ],
        bytes,
    )
        .into_response()
}

/// Page policy from ADR 0005: only the bundle's own inline script and style run,
/// and only the dashboard may frame it. `sandbox` gives the document an opaque
/// origin even on a direct visit, not only inside the dashboard's iframe.
const PLUGIN_PAGE_CSP: &str = "sandbox allow-scripts allow-downloads; default-src 'none'; \
    script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; \
    media-src data: blob:; connect-src 'none'; form-action 'none'; base-uri 'none'; \
    frame-ancestors 'self'";

/// Lets a link the user clicks open a normal tab. The dashboard gives its iframe the same tokens.
const PLUGIN_PAGE_LINK_TOKENS: &str = "allow-popups allow-popups-to-escape-sandbox";

fn plugin_page_csp(opens_links: bool, files: Option<&str>, web_images: bool) -> Cow<'static, str> {
    let mut csp = Cow::Borrowed(PLUGIN_PAGE_CSP);
    if opens_links {
        csp = Cow::Owned(csp.replacen(';', &format!(" {PLUGIN_PAGE_LINK_TOKENS};"), 1));
    }
    if let Some(files) = files {
        let csp_with_files = csp
            .replace("'unsafe-inline'", &format!("'unsafe-inline' {files}"))
            .replacen(
                "img-src ",
                &format!("font-src {files}; img-src {files} "),
                1,
            );
        csp = Cow::Owned(csp_with_files);
    }
    if web_images {
        csp = Cow::Owned(csp.replacen("img-src ", "img-src https: ", 1));
    }
    csp
}

fn declares_browser_open(manifest: &aoe_plugin_api::PluginManifest) -> bool {
    manifest
        .capabilities
        .iter()
        .any(|capability| capability.as_str() == "browser_open")
}

const BRIDGE_SCRIPT_PATH: &str = "/plugin-page-bridge.js";

/// Chrome blocks an opaque frame from fetching the dashboard host, so a page that
/// names the bridge script receives the script body instead of that tag.
fn inline_page_bridge(html: &mut Vec<u8>) {
    let Ok(text) = std::str::from_utf8(html) else {
        return;
    };
    if !text.contains(BRIDGE_SCRIPT_PATH) {
        return;
    }
    let Some(source) = bridge_script_source() else {
        return;
    };
    *html = replace_bridge_script_tags(text, BRIDGE_SCRIPT_PATH, &source).into_bytes();
}

fn bridge_script_source() -> Option<String> {
    #[cfg(feature = "web")]
    {
        crate::server::assets::plugin_page_bridge_source()
    }
    #[cfg(not(feature = "web"))]
    {
        None
    }
}

/// Replaces each bridge script element, matching only a real `src` attribute of a real tag.
fn replace_bridge_script_tags(html: &str, src: &str, body: &str) -> String {
    let mut out = String::new();
    let mut copied = 0;
    let mut i = 0;
    let mut open_svgs = 0usize;
    while let Some(rel) = html[i..].find('<') {
        let start = i + rel;
        if html[start..].starts_with("<!--") {
            let Some(end) = html[start + 4..].find("-->") else {
                break;
            };
            i = start + 4 + end + 3;
            continue;
        }
        if !html[start + 1..].starts_with(|c: char| c.is_ascii_alphabetic()) {
            let rest = &html.as_bytes()[start + 1..];
            let ends = |b: &u8| b.is_ascii_whitespace() || matches!(b, b'/' | b'>');
            if rest.len() > 4 && rest[..4].eq_ignore_ascii_case(b"/svg") && ends(&rest[4]) {
                open_svgs = open_svgs.saturating_sub(1);
            }
            i = start + 1;
            continue;
        }
        // A tag with no end runs to the end of the page, so nothing after it is a tag.
        let Some(tag) = open_tag(html, start) else {
            break;
        };
        i = tag.end;
        // HTML ignores the slash of `<title/>`; inside an SVG it ends the element. A script may be in a
        // `foreignObject`, which is HTML again.
        if open_svgs > 0 && tag.self_closing && !tag.name.eq_ignore_ascii_case("script") {
            continue;
        }
        if tag.name.eq_ignore_ascii_case("svg") && !tag.self_closing {
            open_svgs += 1;
        }
        // Markup inside these is text, not tags.
        if !["script", "style", "textarea", "title"]
            .iter()
            .any(|name| tag.name.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let Some((content_end, close_end)) = close_tag(html, tag.end, tag.name) else {
            break;
        };
        i = close_end;
        if tag.name.eq_ignore_ascii_case("script")
            && tag.src == Some(src)
            && html[tag.end..content_end].trim().is_empty()
        {
            out.push_str(&html[copied..start]);
            out.push_str("<script>");
            out.push_str(body);
            out.push_str("</script>");
            copied = close_end;
        }
    }
    out.push_str(&html[copied..]);
    out
}

struct OpenTag<'a> {
    name: &'a str,
    src: Option<&'a str>,
    self_closing: bool,
    end: usize,
}

/// Reads the start tag at `start`, a `<` with a letter after it, following HTML's attribute rules: a
/// quoted value may hold `>`. None when the page ends inside it.
fn open_tag(html: &str, start: usize) -> Option<OpenTag<'_>> {
    let bytes = html.as_bytes();
    let until = |from: usize, stop: &dyn Fn(u8) -> bool| {
        (from..bytes.len())
            .find(|&at| stop(bytes[at]))
            .unwrap_or(bytes.len())
    };
    let space = |b: u8| b.is_ascii_whitespace();
    let mut i = until(start + 1, &|b| space(b) || matches!(b, b'/' | b'>'));
    let name = &html[start + 1..i];
    let mut src = None;
    loop {
        let gap = i;
        i = until(i, &|b| !space(b) && b != b'/');
        if *bytes.get(i)? == b'>' {
            return Some(OpenTag {
                name,
                src,
                self_closing: html[gap..i].ends_with('/'),
                end: i + 1,
            });
        }
        let attr = i;
        i = until(i + 1, &|b| space(b) || matches!(b, b'/' | b'>' | b'='));
        let attr = &html[attr..i];
        let eq = until(i, &|b| !space(b));
        if bytes.get(eq) != Some(&b'=') {
            continue;
        }
        let at = until(eq + 1, &|b| !space(b));
        let quote = bytes.get(at).copied().filter(|b| matches!(b, b'"' | b'\''));
        let value = if let Some(quote) = quote {
            let close = until(at + 1, &|b| b == quote);
            i = close + 1;
            &html[at + 1..close]
        } else {
            i = until(at, &|b| space(b) || b == b'>');
            &html[at..i]
        };
        // The first of two same-named attributes wins.
        if src.is_none() && attr.eq_ignore_ascii_case("src") {
            src = Some(value);
        }
    }
}

/// Where `</name ...>` starts and ends, searching from `from`.
fn close_tag(html: &str, from: usize, name: &str) -> Option<(usize, usize)> {
    let mut i = from;
    loop {
        let start = i + html[i..].find("</")?;
        let after = start + 2 + name.len();
        let named = html
            .get(start + 2..after)
            .is_some_and(|n| n.eq_ignore_ascii_case(name));
        let ends = html
            .as_bytes()
            .get(after)
            .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'));
        if named && ends {
            return Some((start, after + html[after..].find('>')? + 1));
        }
        i = start + 2;
    }
}

fn plugin_page_response_with(bytes: Vec<u8>, csp: &str) -> Response {
    let mut response = (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "private, no-store"),
            (axum::http::header::X_FRAME_OPTIONS, "SAMEORIGIN"),
        ],
        bytes,
    )
        .into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(csp) {
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_SECURITY_POLICY, value);
    }
    response
}

/// The page for a browser that may keep a copy and asks before each use. The tag covers the policy, so a copy never
/// outlives it, and a 304 repeats the headers, since a browser stores those of the 304.
fn revalidated_page_response(
    bytes: Vec<u8>,
    csp: &str,
    request: &axum::http::HeaderMap,
) -> Response {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new()
        .chain_update(csp)
        .chain_update([0u8])
        .chain_update(&bytes)
        .finalize();
    let tag: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let etag = format!("\"{tag}\"");
    let mut response = if crate::server::runtime::if_none_match(request, &etag) {
        let mut unchanged = plugin_page_response_with(Vec::new(), csp);
        *unchanged.status_mut() = StatusCode::NOT_MODIFIED;
        unchanged
    } else {
        plugin_page_response_with(bytes, csp)
    };
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-cache"),
    );
    headers.insert(
        axum::http::header::ETAG,
        etag.parse().expect("hex is header-safe"),
    );
    response
}

/// The 401 of a page frame. Unlike the JSON one it may be framed, so the viewer sees more than
/// a blank frame, and it tells the dashboard.
pub(crate) fn page_sign_in_failed() -> Response {
    let html =
        "<!doctype html><p>This page could not sign in. Open it again from the dashboard.</p>\
        <script>parent.postMessage({aoeBridge:1,id:0,method:'signInFailed'},'*')</script>";
    let mut response = plugin_page_response_with(html.into(), PLUGIN_PAGE_CSP);
    *response.status_mut() = StatusCode::UNAUTHORIZED;
    response
}

/// `GET /api/plugins/{id}/pages/{page_id}`: the declared `entry` HTML of an
/// active plugin's page. Anything undeclared, missing or escaping 404s.
pub async fn serve_plugin_page(
    Path((id, page_id)): Path<(String, String)>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    // Second layer behind the CSP `sandbox`. Browsers omit `Sec-Fetch-*` outside
    // secure contexts (plain HTTP by LAN IP), so only a non-frame value is refused.
    if headers
        .get("sec-fetch-dest")
        .is_some_and(|v| v.as_bytes() != b"iframe")
    {
        return api_error(
            StatusCode::FORBIDDEN,
            "frame_only",
            "Plugin pages load only inside the dashboard frame",
        );
    }
    // Page script can read its own URL, so a `?token=` must never reach it. A page ticket may:
    // it is spent by now.
    if uri
        .query()
        .is_some_and(|q| !q.starts_with("ticket=") || q.contains('&'))
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "query_not_allowed",
            "Plugin page URLs take no query string but the page ticket",
        );
    }
    let registry = plugin::registry();
    let Some(plugin) = registry.active().find(|p| p.id() == id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Some(dir), Some(rel)) = (
        plugin.dir.clone(),
        plugin.manifest.page_entry(&page_id).map(str::to_string),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let opens_links = declares_browser_open(&plugin.manifest);
    // Featured vouches for the files hashed at load: a page changed in place since is not that release.
    let vouched = plugin
        .loads_web_images(&page_id)
        .then(|| registry.page_revision(&plugin::view::page_url(&id, &page_id)))
        .flatten()
        .map(str::to_string);
    let resolved = tokio::task::spawn_blocking({
        let registry = registry.clone();
        let page_id = page_id.clone();
        move || {
            let path = resolve_plugin_file(&dir, &rel, aoe_plugin_api::page_entry_path_ok)?;
            let plugin = registry.get(&id)?;
            let files = plugin
                .manifest
                .page_files(&page_id)
                .and_then(|folder| registry.page_folder(plugin, folder))
                .map(|folder| page_files_address(&id, folder.key()));
            Some((path, files))
        }
    })
    .await;
    let Ok(Some((path, files))) = resolved else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let files_source = files
        .as_deref()
        .and_then(|address| page_files_source(&headers, &uri, address));
    match tokio::fs::read(&path).await {
        Ok(mut bytes) => {
            let web_images = vouched
                .is_some_and(|revision| revision == plugin.page_revision_of(&page_id, &bytes));
            let csp = plugin_page_csp(opens_links, files_source.as_deref(), web_images);
            inline_page_bridge(&mut bytes);
            if let (Some(address), Ok(html)) = (files, std::str::from_utf8(&bytes)) {
                bytes = html.replace(PAGE_FILES_PREFIX, &address).into_bytes();
            }
            // With a ticket every address is new, so a copy would never be used again.
            if uri.query().is_some() {
                plugin_page_response_with(bytes, &csp)
            } else {
                revalidated_page_response(bytes, &csp, &headers)
            }
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `POST /api/plugins/{id}/pages/{page_id}/ticket`: before framing a page, the dashboard
/// lets a device-bound session hand that frame load a short-lived, page-scoped cookie, since
/// a frame navigation cannot carry the binding header. A token holder gets a one-time ticket
/// for the frame's address instead, since the frame's cookie may be missing.
pub async fn mint_plugin_page_ticket(
    State(state): State<std::sync::Arc<AppState>>,
    Path((id, page_id)): Path<(String, String)>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
) -> Response {
    let declared = plugin::registry()
        .active()
        .any(|p| p.id() == id && p.manifest.page_entry(&page_id).is_some());
    if !declared {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut response = (
        StatusCode::NO_CONTENT,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
    )
        .into_response();
    if let Some(axum::Extension(AuthenticatedBrowserSession(session_id))) = session {
        let ticket = state
            .login_manager
            .mint_page_ticket(Some(&session_id), &id, &page_id)
            .await;
        let cookie = crate::server::login::build_page_ticket_cookie(
            &ticket,
            &plugin::view::page_url(&id, &page_id),
            state.behind_tunnel,
        );
        response.headers_mut().append(
            axum::http::header::SET_COOKIE,
            cookie.parse().expect("manifest ids are header-safe"),
        );
    } else if !state.login_manager.is_enabled() && !state.token_manager.is_no_auth().await {
        let ticket = state
            .login_manager
            .mint_page_ticket(None, &id, &page_id)
            .await;
        return (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            axum::Json(serde_json::json!({ "ticket": ticket })),
        )
            .into_response();
    }
    response
}

/// One active plugin command, normalized for the dashboard command palette and
/// keymap: the namespaced `fqid`, its declared keybind chords, and its optional
/// client-executed `action`. The web binds and renders these without parsing
/// raw manifests.
#[derive(Serialize)]
struct PluginCommandView {
    #[serde(flatten)]
    entry: crate::daemon::PluginCommandEntry,
    keybinds: Vec<String>,
    action: Option<aoe_plugin_api::ClientAction>,
}

/// `GET /api/plugins/commands`: active plugins' contributed commands, each with
/// the chords bound to it and its client action. Reads the registry (manifests),
/// not workers, so it is safe in read-only mode.
pub async fn plugin_commands(State(state): State<std::sync::Arc<AppState>>) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let registry = plugin::registry();
    let mut commands = Vec::new();
    for p in registry.active() {
        let plugin_id = p.id().to_string();
        for c in &p.manifest.commands {
            let fqid = format!("plugin.{plugin_id}.{}", c.id);
            let keybinds = p
                .manifest
                .keybinds
                .iter()
                .filter(|kb| kb.command == c.id || kb.command == fqid)
                .map(|kb| kb.key.clone())
                .collect();
            use crate::daemon::{
                PluginCliContext, PluginCliGroup, PluginCliSupport, PluginCommandEntry,
                PLUGIN_CLI_VERSION,
            };
            let cli = c.cli.map(|context| PluginCliSupport {
                version: PLUGIN_CLI_VERSION,
                context: match context {
                    aoe_plugin_api::CommandCliContext::Daemon => PluginCliContext::Daemon,
                    aoe_plugin_api::CommandCliContext::Session => PluginCliContext::Session,
                },
                verb: c.id.clone(),
                group: c
                    .group
                    .as_deref()
                    .and_then(|id| {
                        p.manifest
                            .command_groups
                            .iter()
                            .find(|group| group.id == id)
                    })
                    .map(|group| PluginCliGroup {
                        verb: group.id.clone(),
                        about: group.about.clone(),
                    }),
            });
            commands.push(PluginCommandView {
                entry: PluginCommandEntry {
                    fqid,
                    plugin_id: plugin_id.clone(),
                    id: c.id.clone(),
                    title: c.title.clone(),
                    description: c.description.clone(),
                    cli,
                },
                keybinds,
                action: c.action.clone(),
            });
        }
    }
    Json(json!({ "commands": commands })).into_response()
}

/// `GET /api/plugins/ui-state`: the plugin host's aggregated UI-state snapshot
/// Includes worker slots, notifications, and active plugin pages.
pub async fn plugin_ui_state(
    State(state): State<std::sync::Arc<AppState>>,
    principal: Option<axum::Extension<Principal>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let registry = plugin::registry();
    // Clients poll this route, so read the config only for a page that depends on a setting.
    let enabled = || registry.all().iter().filter(|p| p.enabled);
    let config = if enabled().any(|p| p.has_conditional_page()) {
        tokio::task::spawn_blocking(crate::session::Config::load_or_warn)
            .await
            .unwrap_or_default()
    } else {
        crate::session::Config::default()
    };
    let mut pages: Vec<_> = registry
        .active()
        .flat_map(|p| p.pages(&config, &registry))
        .collect();
    if let Some(host) = &state.plugin_host {
        let workers = host.worker_names(&registry).await;
        for page in pages.iter_mut().filter(|page| page.search) {
            page.search_worker = workers.get(&page.plugin_id).cloned();
        }
    } else {
        // No worker runs, so nobody answers a search.
        pages.iter_mut().for_each(|page| page.search = false);
    }
    // Only the terminal app lists these. A dashboard must not wait for tmux, and its plugin pages
    // must not learn about each other's.
    let mut terminal_pages = Vec::new();
    if authorize(principal.as_deref(), Capability::NativeInteraction) {
        terminal_pages.extend(enabled().flat_map(|p| p.terminal_pages(&config)));
        terminal_pages = with_stopped_pages(&state, terminal_pages).await;
    }
    let empty = || json!({ "entries": [], "notifications": [] });
    let mut body = match state.plugin_host.as_ref().map(|h| h.ui_snapshot()) {
        Some(snapshot) => serde_json::to_value(snapshot).unwrap_or_else(|e| {
            // Serializing the snapshot should never fail; keep the response
            // shape stable rather than returning JSON null if it does.
            tracing::warn!(target: "serve.api", "failed to serialize plugin UI snapshot: {e}");
            empty()
        }),
        None => empty(),
    };
    body["pages"] = json!(pages);
    body["terminal_pages"] = json!(terminal_pages);
    body["registry_revision"] = json!(plugin::registry_revision());
    body["config_revision"] = json!(crate::session::config::config_revision());
    mark_lazy_panes(&mut body);
    annotate_entry_plugin_names(&mut body);
    // The snapshot is ordered, so equal state serializes to equal bytes. `no-cache` makes the browser revalidate
    // and reuse its stored body on a 304.
    let bytes = serde_json::to_vec(&body).unwrap_or_default();
    let etag = format!("\"{:016x}\"", {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        hasher.finish()
    });
    let validators = [
        (axum::http::header::ETAG, etag.clone()),
        (
            axum::http::header::CACHE_CONTROL,
            "private, no-cache".into(),
        ),
    ];
    if crate::server::runtime::if_none_match(&headers, &etag) {
        return (StatusCode::NOT_MODIFIED, validators).into_response();
    }
    (
        validators,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        bytes,
    )
        .into_response()
}

/// Marks the pages whose worker gave up or whose program ended, and names the running views.
async fn with_stopped_pages(
    state: &AppState,
    mut pages: Vec<plugin::ui_state::TerminalPage>,
) -> Vec<plugin::ui_state::TerminalPage> {
    use plugin::ui_state::TerminalPageState;
    if pages.is_empty() {
        return pages;
    }
    if let Some(host) = &state.plugin_host {
        let crashed = host.crashed_workers().await;
        for page in &mut pages {
            if page.state == TerminalPageState::Ready && crashed.contains(&page.plugin_id) {
                page.state = TerminalPageState::Stopped;
            }
        }
    }
    let unmarked = pages.clone();
    tokio::task::spawn_blocking(move || {
        plugin::page_terminal::mark_views(&mut pages);
        pages
    })
    .await
    .unwrap_or(unmarked)
}

/// Tells the dashboard which pane entries are stubs whose content it fetches on open.
fn mark_lazy_panes(body: &mut serde_json::Value) {
    let Some(entries) = body["entries"].as_array_mut() else {
        return;
    };
    for entry in entries {
        let lazy = entry["slot"] == "pane"
            && entry["plugin_id"]
                .as_str()
                .zip(entry["id"].as_str())
                .is_some_and(|(plugin_id, id)| {
                    plugin::registry()
                        .get(plugin_id)
                        .is_some_and(|p| p.manifest.pane_lazy(id))
                });
        if lazy {
            entry["lazy"] = json!(true);
        }
    }
}

/// Adds each entry's plugin display name and whether its row links may open.
fn annotate_entry_plugin_names(body: &mut serde_json::Value) {
    let Some(entries) = body["entries"].as_array_mut() else {
        return;
    };
    let registry = plugin::registry();
    for entry in entries {
        let id = entry["plugin_id"].as_str().unwrap_or_default();
        let plugin = registry.get(id);
        let name = plugin
            .map(|p| p.manifest.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        let links_openable =
            plugin.is_some_and(|p| p.active() && declares_browser_open(&p.manifest));
        entry["plugin_name"] = json!(name);
        entry["links_openable"] = json!(links_openable);
    }
}

/// `GET /api/plugins/updates`: which installed external plugins have an update
/// available. An explicit, on-demand network check (the dashboard "Check for
/// updates" button), kept off the always-on `GET /api/plugins` list path so a
/// settings render never blocks on git/network. Allowed in read-only mode, where
/// the result is returned and not saved.
pub async fn plugin_updates(State(state): State<std::sync::Arc<AppState>>) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let shutdown = state.shutdown.clone();
    let save = !state.read_only;
    let (updates, saved) = match state
        .runtime
        .work
        .run("server.plugin_update_check", async move {
            plugin::update_check::check_now(&shutdown, save).await
        })
        .await
    {
        Ok(_) if state.shutdown.is_cancelled() => {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            tracing::warn!(target: "plugin.install", "could not check plugins for updates: {error:#}");
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_error",
                "Cannot read plugin configuration or lockfile",
            );
        }
        Err(crate::runtime_work::RuntimeWorkError::ShuttingDown) => {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Err(crate::runtime_work::RuntimeWorkError::Interrupted) => {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    // `saved`: the cache now holds this check, or a newer one.
    Json(json!({ "updates": updates, "saved": saved })).into_response()
}

/// `GET /api/plugins/updates/cached`: the Daemon's last check, with no network,
/// and `pending`: the updates to announce (checks on, not dismissed).
pub async fn cached_plugin_updates(State(state): State<std::sync::Arc<AppState>>) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    match tokio::task::spawn_blocking(plugin::update_check::snapshot).await {
        Ok(Ok(snapshot)) => Json(snapshot).into_response(),
        Ok(Err(error)) => {
            tracing::warn!(target: "plugin.install", "could not read cached plugin updates: {error:#}");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_error",
                "Cannot read plugin configuration or lockfile",
            )
        }
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
pub struct DismissUpdatesBody {
    pub updates: Vec<plugin::update_check::PendingUpdate>,
}

/// `POST /api/plugins/updates/dismiss`: hide the update notice for these versions.
/// A display preference like the AoE update dismissal, so no elevation.
pub async fn dismiss_plugin_update_notice(
    State(state): State<std::sync::Arc<AppState>>,
    Json(body): Json<DismissUpdatesBody>,
) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    match tokio::task::spawn_blocking(move || plugin::update_check::dismiss(&body.updates)).await {
        Ok(Ok(())) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Ok(Err(e)) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "save_failed",
            format!("{e:#}"),
        ),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
pub struct DiscoverQuery {
    #[serde(default)]
    pub q: Option<String>,
}

/// `GET /api/plugins/discover?q=`: search the `aoe-plugin` GitHub topic. The
/// dashboard "Search GitHub" button. Browse-only: the dashboard has no install
/// path (capability approval needs a terminal), so each result carries an
/// `install_command` the user copies. On a GitHub failure (notably the
/// unauthenticated search rate limit) the message is returned for the UI to
/// show, rather than a generic 500.
pub async fn plugin_discover(
    State(state): State<std::sync::Arc<AppState>>,
    Query(query): Query<DiscoverQuery>,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    match plugin::discover::discover(query.q.as_deref()).await {
        Ok(results) => Json(json!({ "results": results })).into_response(),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, "discover_failed", format!("{e:#}")),
    }
}

#[derive(Deserialize)]
pub struct DetailsQuery {
    pub source: String,
}

/// `GET /api/plugins/details?source=gh:owner/repo`: the on-demand detail for one
/// plugin source (manifest fields + release tags) backing the dashboard detail
/// modal. Allowed in read-only mode; reads remote state and mutates nothing.
pub async fn plugin_details(
    State(state): State<std::sync::Arc<AppState>>,
    Query(query): Query<DetailsQuery>,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    match plugin::discover::details(&query.source).await {
        Ok(detail) => Json(detail).into_response(),
        // `details()` only hard-errors on an invalid / unsupported `source`; a
        // GitHub fetch failure is reported in-band (manifest_error / empty
        // release tags), so a hard error here is bad client input, not an
        // upstream outage.
        Err(e) => api_error(StatusCode::BAD_REQUEST, "invalid_source", format!("{e:#}")),
    }
}

/// `GET /api/plugins/{id}/sessions`: the sessions a page bridge serves an
/// active plugin declaring `session.read`, in the rows its worker's
/// `sessions.list` returns rather than the wider `GET /api/sessions` rows.
pub async fn plugin_sessions(
    State(state): State<std::sync::Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    if !active_plugin_declares(&id, CAP_SESSION_READ) {
        return api_error(
            StatusCode::FORBIDDEN,
            "capability_denied",
            format!("Plugin {id} does not declare {CAP_SESSION_READ}"),
        );
    }
    let _namespace = state.profile_namespace.read().await;
    // The worker's `sessions.list` scope: the host's profile, and only structured sessions in CityHall.
    let profile = crate::session::config::effective_profile(&state.served_profile());
    let instances = state.instances.read().await;
    let sessions: Vec<_> = instances
        .iter()
        .filter(|inst| inst.effective_profile() == profile)
        .filter(|inst| !state.cityhall_mode || inst.is_structured())
        .map(plugin::host_api::session_summary)
        .collect();
    Json(json!({ "sessions": sessions })).into_response()
}

const PANE_RENDER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Deserialize)]
pub struct PluginPaneQuery {
    pub session_id: String,
}

/// `GET /api/plugins/{id}/panes/{pane_id}?session_id=`: the content of a lazy
/// pane, rendered by the worker on request and never stored in the UI snapshot.
pub async fn plugin_pane(
    State(state): State<std::sync::Arc<AppState>>,
    Path((id, pane_id)): Path<(String, String)>,
    Query(query): Query<PluginPaneQuery>,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let manifest_hash = plugin::registry()
        .get(&id)
        .filter(|p| p.active() && p.manifest.pane_lazy(&pane_id))
        .map(|p| p.manifest_hash.clone());
    let Some(manifest_hash) = manifest_hash else {
        return api_error(
            StatusCode::NOT_FOUND,
            "unknown_pane",
            format!("Plugin {id} has no lazy pane {pane_id}"),
        );
    };
    if !state
        .instances
        .read()
        .await
        .iter()
        .any(|i| i.id == query.session_id)
    {
        return api_error(
            StatusCode::NOT_FOUND,
            "unknown_session",
            format!("No session {}", query.session_id),
        );
    }
    let Some(host) = state.plugin_host.as_ref() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_host",
            "Plugin host is not running",
        );
    };
    let params = json!({ "id": pane_id, "session_id": query.session_id });
    let rendered = match host
        .request_worker(
            WorkerRef {
                plugin_id: &id,
                manifest_hash: &manifest_hash,
            },
            "ui.pane.render",
            params,
            PANE_RENDER_TIMEOUT,
        )
        .await
    {
        Ok(rendered) => rendered,
        Err(WorkerRequestError::NoWorker) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "no_worker",
                format!("No running worker for plugin {id}"),
            )
        }
        Err(WorkerRequestError::Timeout) => {
            return api_error(
                StatusCode::GATEWAY_TIMEOUT,
                "pane_timeout",
                format!("Plugin {id} did not render pane {pane_id} in time"),
            )
        }
        Err(e) => {
            return api_error(
                StatusCode::BAD_GATEWAY,
                "pane_failed",
                format!("Plugin {id} could not render pane {pane_id}: {e}"),
            )
        }
    };
    match plugin::ui_state::validate_rendered_pane(&rendered) {
        Ok(payload) => Json(payload).into_response(),
        Err(e) => api_error(
            StatusCode::BAD_GATEWAY,
            "invalid_pane",
            format!("Plugin {id} rendered an invalid pane {pane_id}: {e}"),
        ),
    }
}

#[derive(Deserialize)]
pub struct PluginActionBody {
    /// The worker method to invoke (the plugin names it in its UI action
    /// payload, e.g. `github.refresh`).
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
    /// The session whose UI fired the action, if any. The host reads the
    /// baseline revision for this `(plugin, session)` scope so the dashboard
    /// waits only for that scope's re-pushed state. It is merged into
    /// `params.session_id` before forwarding to the worker.
    #[serde(default)]
    pub session_id: Option<String>,
}

/// `POST /api/plugins/{id}/action`: forward a dashboard UI action to the
/// plugin's worker as a fire-and-forget JSON-RPC notification.
/// The worker is the trust boundary: it acts only on methods it implements and
/// ignores the rest, so this never waits for or returns a worker result.
///
/// Gated on read-write mode only, not elevation. Unlike enable/disable, a UI
/// action does not mutate host-managed state (config, registry, grants,
/// lockfile) and grants no new host capability, so it does not warrant the
/// passphrase step-up, the same reasoning as `update_theme` in `system.rs`.
/// A routine `github.refresh` should not prompt for the passphrase.
pub async fn invoke_plugin_action(
    State(state): State<std::sync::Arc<AppState>>,
    Path(id): Path<String>,
    // Option: an unstamped request is stamped `token`, the least trusted origin.
    principal: Option<axum::Extension<Principal>>,
    body: Result<Json<PluginActionBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    // Plugin panes are hidden in CityHall (plugins are display only).
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.as_ref() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_host",
            "Plugin host is not running",
        );
    };
    // Read the UI revision now rather than the value the dashboard last polled:
    // that one is stale, so an unrelated push since would already exceed it and
    // clear the spinner early. Scoped to the firing session so another session's
    // activity cannot move it.
    let baseline_revision = host.ui_revision(&id, body.session_id.as_deref());
    // Forward the firing session so a per-session action can scope its work.
    // A worker that does not use it ignores it.
    let mut params = body.params;
    strip_composer_snapshot_without_capability(&id, &mut params);
    if let Some(sid) = &body.session_id {
        match &mut params {
            serde_json::Value::Object(map) => {
                map.insert("session_id".into(), serde_json::Value::String(sid.clone()));
            }
            serde_json::Value::Null => params = json!({ "session_id": sid }),
            _ => {}
        }
    } else if let serde_json::Value::Object(map) = &mut params {
        map.remove("session_id");
    }
    tracing::debug!(target: "plugin.host", plugin = %id, method = %body.method, principal = ?principal.as_ref().map(|p| &p.0), "forwarding plugin action");
    if !stamp_origin(&mut params, principal.as_ref().map(|p| &p.0)) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_params",
            "Plugin action params must be a JSON object",
        );
    }
    if host.notify_worker(&id, &body.method, params).await {
        (
            StatusCode::ACCEPTED,
            Json(json!({ "ok": true, "baseline_revision": baseline_revision })),
        )
            .into_response()
    } else {
        api_error(
            StatusCode::NOT_FOUND,
            "no_worker",
            format!("No running worker for plugin {id}"),
        )
    }
}

/// `POST /api/plugins/{id}/provider-calls/{name}`: call the active plugin's declared
/// `provider.<name>` worker method with the request body as params and return its result.
/// The manifest fixes the method, timeout and size caps; see `plugin::provider_call`.
///
/// Read-write only, no elevation: it mutates no host-managed state and grants no capability.
/// Unlike `invoke_plugin_action` it does not stamp `origin`, so params may be any JSON value.
pub async fn invoke_plugin_provider_call(
    State(state): State<std::sync::Arc<AppState>>,
    Path((id, name)): Path<(String, String)>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let Json(params) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.as_ref() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_host",
            "Plugin host is not running",
        );
    };
    match plugin::provider_call::call_active(host.as_ref(), &id, &name, params).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => super::api_error_with_code_header(error.api_code(), error.to_string()),
    }
}

#[derive(Deserialize)]
pub struct PageSearchQuery {
    pub q: String,
}

/// `GET /api/plugins/{id}/pages/{page_id}/search`: what the page's plugin finds for the typed text.
/// Closed in CityHall like the search in conversations; with `--read-only` no plugin runs, so
/// nobody answers.
pub async fn search_plugin_page(
    State(state): State<std::sync::Arc<AppState>>,
    Path((id, page_id)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<PageSearchQuery>,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let Some(host) = state.plugin_host.as_ref() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_host",
            "Plugin host is not running",
        );
    };
    match plugin::page_search::search_active(host.as_ref(), &id, &page_id, &query.q).await {
        Ok(found) => Json(found).into_response(),
        Err(error) => super::api_error_with_code_header(error.api_code(), error.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum InvokeCommandBody {
    Cli(crate::daemon::PluginCliRequest),
    Ui(UiCommandInvocation),
}

#[derive(Deserialize)]
pub struct UiCommandInvocation {
    session_id: String,
    #[serde(default, rename = "cli", deserialize_with = "reject_cli_field")]
    _cli: (),
}

fn reject_cli_field<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(serde::de::Error::custom(
        "CLI fields cannot appear in a UI invocation",
    ))
}

/// `POST /api/plugins/commands/{fqid}/invoke`: run a CLI request for a result,
/// or queue the existing `plugin.command.invoke` notification for a UI request.
///
/// This is the invocation path for a command with no client `action` (the
/// GitHub plugin's `status` / `refresh`), which the palette and keybinds cannot
/// reach through `open-ui-link`. Unlike `/action` (an arbitrary caller-named
/// worker method), the command is resolved from the registry and must exist,
/// carry no client action (a client action runs on the surface, not the
/// worker), and name a live session. The fixed `plugin.command.invoke` method
/// carries `{ command, session_id }`; the worker acts on commands it knows and
/// ignores the rest.
///
/// Read-write only, no elevation, the same reasoning as `invoke_plugin_action`:
/// it mutates no host-managed state and grants no capability.
pub async fn invoke_plugin_command(
    State(state): State<std::sync::Arc<AppState>>,
    Path(fqid): Path<String>,
    Json(body): Json<InvokeCommandBody>,
) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    // Plugin commands are not surfaced in CityHall (plugins are display only).
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let body = match body {
        InvokeCommandBody::Cli(request) => {
            return invoke_cli_command(&state, &fqid, request.cli).await
        }
        InvokeCommandBody::Ui(body) => body,
    };
    // Preserve the FQID lookup for UI notifications. CLI calls use structured identity.
    let mut resolved: Option<(String, bool)> = None;
    for p in plugin::registry().active() {
        let plugin_id = p.id().to_string();
        for c in &p.manifest.commands {
            if fqid == format!("plugin.{plugin_id}.{}", c.id) {
                resolved = Some((plugin_id.clone(), c.action.is_some()));
            }
        }
    }
    let Some((plugin_id, has_action)) = resolved else {
        return api_error_with_code_header(
            crate::daemon::ApiErrorCode::UnknownCommand,
            format!("No active plugin command {fqid}"),
        );
    };
    if has_action {
        return api_error(
            StatusCode::BAD_REQUEST,
            "client_action_command",
            format!(
                "{fqid} carries a client action; it is executed on the surface, not the worker"
            ),
        );
    }
    if !state
        .instances
        .read()
        .await
        .iter()
        .any(|i| i.id == body.session_id)
    {
        return api_error_with_code_header(
            crate::daemon::ApiErrorCode::UnknownSession,
            format!("No session {}", body.session_id),
        );
    }
    let Some(host) = state.plugin_host.as_ref() else {
        return api_error_with_code_header(
            crate::daemon::ApiErrorCode::NoHost,
            "Plugin host is not running",
        );
    };
    let params = json!({ "command": fqid, "session_id": body.session_id });
    if host
        .notify_worker(&plugin_id, "plugin.command.invoke", params)
        .await
    {
        (StatusCode::ACCEPTED, Json(json!({ "ok": true }))).into_response()
    } else {
        api_error_with_code_header(
            crate::daemon::ApiErrorCode::NoWorker,
            format!("No running worker for plugin {plugin_id}"),
        )
    }
}

async fn invoke_cli_command(
    state: &AppState,
    fqid: &str,
    request: crate::daemon::PluginCliInvocation,
) -> Response {
    use crate::daemon::{
        plugin_cli_argv_fits, ApiErrorCode as Code, PluginCliResult, PLUGIN_CLI_DEADLINE,
        PLUGIN_CLI_VERSION,
    };
    use crate::plugin::worker_requests::{WorkerRef, WorkerRequestError};
    use aoe_plugin_api::CommandCliContext;
    use tokio::time::Instant;

    let deadline = Instant::now() + PLUGIN_CLI_DEADLINE;
    let refuse = api_error_with_code_header;
    if request.version != PLUGIN_CLI_VERSION {
        return refuse(
            Code::PluginCliUnsupported,
            "This plugin command invocation version is not supported.",
        );
    }
    if !plugin_cli_argv_fits(&request.argv) {
        return refuse(
            Code::PluginCliArguments,
            "Use at most 128 arguments totaling 16 KiB.",
        );
    }

    let registry = plugin::registry();
    let target = registry
        .get(&request.plugin_id)
        .filter(|p| p.active())
        .and_then(|plugin| {
            let command = plugin
                .manifest
                .commands
                .iter()
                .find(|command| command.id == request.command_id)?;
            Some((plugin, command))
        });
    let Some((plugin, command)) = target.filter(|_| request.fqid() == fqid) else {
        return refuse(
            Code::UnknownCommand,
            "The selected plugin no longer offers this command.",
        );
    };

    match (
        command.cli,
        command.action.is_some(),
        request.session_id.as_deref(),
    ) {
        (None, _, _) | (_, true, _) => {
            return refuse(
                Code::PluginCliUnsupported,
                "This plugin command is not available from the CLI.",
            );
        }
        (Some(CommandCliContext::Daemon), false, None)
        | (Some(CommandCliContext::Session), false, Some(_)) => {}
        (_, false, _) => {
            return refuse(
                Code::PluginCliContext,
                "The command's Session context does not match the request.",
            );
        }
    }

    let Some(host) = &state.plugin_host else {
        return refuse(
            Code::NoHost,
            "Plugin workers are unavailable on this Daemon.",
        );
    };
    let worker = WorkerRef {
        plugin_id: plugin.id(),
        manifest_hash: &plugin.manifest_hash,
    };
    let session_id = request.session_id.as_deref();
    let mut params = json!({ "command_id": request.command_id, "argv": request.argv });
    if let Some(id) = session_id {
        params["session_id"] = id.into();
    }
    let context = async {
        let Some(id) = session_id else {
            return Ok(None);
        };
        let instances = state.instances.read().await;
        if !instances.iter().any(|session| session.id == id) {
            return Err(WorkerRequestError::ContextGone);
        }
        Ok(Some(instances))
    };
    let reply = host
        .request_active_worker(worker, "plugin.command.run", params, deadline, context)
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(WorkerRequestError::NoWorker | WorkerRequestError::QueueFull) => {
            return refuse(
                Code::NoWorker,
                "The plugin worker is not available to run this command.",
            );
        }
        Err(WorkerRequestError::Superseded) => {
            return refuse(
                Code::UnknownCommand,
                "The plugin command changed before it could run.",
            );
        }
        Err(WorkerRequestError::MethodNotFound) => {
            return refuse(
                Code::PluginCliUnsupported,
                "The plugin worker does not support CLI commands.",
            );
        }
        Err(WorkerRequestError::ContextGone) => {
            return refuse(
                Code::UnknownSession,
                "That Session does not exist on this Daemon.",
            );
        }
        Err(WorkerRequestError::AdmissionTimeout) => {
            return refuse(
                Code::PluginCliAdmissionTimeout,
                "The Daemon timed out before sending the command.",
            );
        }
        Err(WorkerRequestError::Timeout) => {
            return refuse(
                Code::PluginCliTimeout,
                "The plugin command timed out. Its outcome is unknown.",
            );
        }
        Err(WorkerRequestError::WorkerGone) => {
            return refuse(
                Code::PluginCliWorkerGone,
                "The plugin worker stopped before answering. The command's outcome is unknown.",
            );
        }
        Err(WorkerRequestError::Rejected) => {
            return refuse(
                Code::PluginCliReply,
                "The plugin worker did not return a command result.",
            );
        }
    };
    match serde_json::from_value::<PluginCliResult>(reply) {
        Ok(result) if result.valid() => Json(result).into_response(),
        _ => refuse(
            Code::PluginCliReply,
            "The plugin worker returned an invalid command result.",
        ),
    }
}

fn active_plugin_declares(plugin_id: &str, capability: &str) -> bool {
    plugin::registry()
        .get(plugin_id)
        .filter(|p| p.active())
        .is_some_and(|p| {
            p.manifest
                .capabilities
                .iter()
                .any(|cap| cap.as_str() == capability)
        })
}

/// Sets `params.origin` from the caller's principal, replacing any client value.
/// `dashboard` is a signed-in browser login; `socket` the daemon's Unix socket;
/// `token` any other caller. Returns false when `params` cannot carry the field.
fn stamp_origin(params: &mut serde_json::Value, principal: Option<&Principal>) -> bool {
    let origin = match principal {
        Some(Principal::Device) => "dashboard",
        Some(Principal::LocalPeer { .. }) => "socket",
        Some(Principal::TokenHolder) | None => "token",
    };
    if params.is_null() {
        *params = json!({});
    }
    let Some(map) = params.as_object_mut() else {
        return false;
    };
    map.insert("origin".into(), origin.into());
    true
}

fn strip_composer_snapshot_without_capability(plugin_id: &str, params: &mut serde_json::Value) {
    if active_plugin_declares(plugin_id, CAP_COMPOSER_READ) {
        return;
    }
    if let serde_json::Value::Object(map) = params {
        map.remove("composer");
    }
}

/// `GET /api/plugins/{id}/update/preview`: classify the available update for one
/// installed external plugin (no_update / safe_update / consent_required) and,
/// when consent is required, return the structured disclosure the dashboard and
/// TUI render. Gated on read-write mode only, NOT elevation: it mutates no host
/// state and it powers the approval UI, so a non-elevated session must be able
/// to fetch the capability diff before deciding (elevation is required on the
/// actual apply). Network failures (no release, dead remote) surface as a 502.
pub async fn plugin_update_preview(
    State(state): State<std::sync::Arc<AppState>>,
    principal: Option<axum::Extension<Principal>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    if state.read_only {
        return super::read_only_response();
    }
    if let Err(resp) = update_source_gate(&id, principal.as_deref()).await {
        return resp;
    }
    match plugin::install::preview_update(
        &id,
        authorize(principal.as_deref(), Capability::LocalPluginSource),
    )
    .await
    {
        Ok(preview) => Json(preview).into_response(),
        Err(e) => preview_failure(e),
    }
}

/// `POST /api/plugins/{id}/update/apply`: apply an update the user approved in
/// the dashboard, granting whatever the fetched manifest declares. A privileged
/// host mutation (it can expand the capability set and run build steps), so it
/// is gated on read-write mode AND elevation, like enable/disable. Runs as a
/// host-side job so the build is observable; returns a `job_id` the dashboard
/// polls for the live log. A fingerprint mismatch (the remote moved since the
/// preview) surfaces as a failed job, which the UI recovers from by
/// re-previewing.
pub async fn apply_plugin_update(
    State(state): State<std::sync::Arc<AppState>>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
    Path(id): Path<String>,
    Json(body): Json<ApplyUpdateBody>,
) -> Response {
    if let Err(resp) = mutation_gate(&state, session.as_deref(), loopback.as_deref()).await {
        return resp;
    }
    if let Err(resp) = update_source_gate(&id, loopback.as_deref()).await {
        return resp;
    }
    let allow_local_source = authorize(loopback.as_deref(), Capability::LocalPluginSource);
    let plugin_id = id.clone();
    let fingerprint = body.expected_fingerprint;
    let host = state.plugin_host.clone();
    start_job(state, PluginJobKind::Update, id, move |log| async move {
        plugin::install::apply_update(&plugin_id, fingerprint, allow_local_source, log).await?;
        #[cfg(test)]
        {
            let path = plugin::plugins_dir()?.join(&plugin_id);
            tokio::task::spawn_blocking(move || plugin::fetch::test_gate::reach(&path, "restart"))
                .await?;
        }
        if let Some(host) = host {
            host.restart_worker(&plugin_id, &plugin::registry()).await;
        }
        Ok(())
    })
    .await
}

#[derive(Deserialize)]
pub struct DismissUpdateBody {
    /// The fingerprint of the update the user declined, from the preview.
    pub fingerprint: String,
    /// The consent's `notice_version` and `notice_source`, so its notice is
    /// dismissed too. A tab loaded before a Daemon update sends neither.
    pub version: Option<String>,
    pub source: Option<String>,
}

/// `POST /api/plugins/{id}/update/dismiss`: record that the user declined an
/// available update, so the popup and the auto-update notification stop nagging
/// until the next version. Mutates host config and suppresses a security
/// signal, so it is gated like apply (read-write + elevation).
pub async fn dismiss_plugin_update(
    State(state): State<std::sync::Arc<AppState>>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
    Path(id): Path<String>,
    Json(body): Json<DismissUpdateBody>,
) -> Response {
    if let Err(resp) = mutation_gate(&state, session.as_deref(), loopback.as_deref()).await {
        return resp;
    }
    let plugin = id.clone();
    let fingerprint = body.fingerprint;
    let result =
        tokio::task::spawn_blocking(move || plugin::install::dismiss_update(&id, &fingerprint))
            .await;
    match result {
        Ok(Ok(())) => {
            tracing::debug!(target: "plugin.host", %plugin, "plugin update dismissed");
            if let (Some(version), Some(source)) = (body.version, body.source) {
                let notice = plugin::update_check::PendingUpdate {
                    id: plugin.clone(),
                    version,
                    source,
                };
                if let Err(e) = plugin::update_check::dismiss(&[notice]) {
                    tracing::warn!(target: "plugin.host", %plugin, "its update notice stays: {e:#}");
                }
            }
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        Ok(Err(e)) => api_error(StatusCode::BAD_REQUEST, "plugin_error", format!("{e:#}")),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
pub struct SetEnabledBody {
    pub enabled: bool,
}

/// `POST /api/plugins/{id}/enabled`
pub async fn set_plugin_enabled(
    State(state): State<std::sync::Arc<AppState>>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
    Path(id): Path<String>,
    Json(body): Json<SetEnabledBody>,
) -> Response {
    if let Err(resp) = mutation_gate(&state, session.as_deref(), loopback.as_deref()).await {
        return resp;
    }
    let plugin = id.clone();
    let enabled = body.enabled;
    let result =
        tokio::task::spawn_blocking(move || plugin::install::set_enabled(&id, body.enabled)).await;
    match result {
        Ok(Ok(())) => {
            // set_enabled reloaded the on-disk registry; reconcile the live
            // host so enabling launches the worker and disabling tears it down
            // without a daemon restart. reconcile is async, so it runs after
            // the sync spawn_blocking returns, never inside it.
            if let Some(host) = state.plugin_host.clone() {
                host.reconcile(&crate::plugin::registry()).await;
            }
            list_plugins(State(state)).await
        }
        Ok(Err(e)) if e.is::<crate::daemon::lifecycle::TransactionBusy>() => {
            super::api_error_with_code_header(
                crate::daemon::ApiErrorCode::LifecycleLocked,
                format!("{e:#}"),
            )
        }
        Ok(Err(e)) => {
            tracing::warn!(target: "plugin.host", %plugin, enabled, error = %format!("{e:#}"), "plugin toggle failed");
            api_error(StatusCode::BAD_REQUEST, "plugin_error", format!("{e:#}"))
        }
        Err(e) => {
            tracing::warn!(target: "plugin.host", %plugin, enabled, error = %e, "plugin toggle task failed");
            api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
        }
    }
}

/// The user waits for the view meanwhile.
const LINK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// `POST /api/plugins/{id}/pages/{page_id}/terminal`: the tmux session of the page's terminal view,
/// started if it isn't running, or again with `restart`. Only a local owner can use a tmux session,
/// so only one may start it.
pub async fn open_plugin_page_terminal(
    State(state): State<std::sync::Arc<AppState>>,
    principal: Option<axum::Extension<Principal>>,
    Path((id, page_id)): Path<(String, String)>,
    Json(body): Json<PluginPageTerminalBody>,
) -> Response {
    use crate::daemon::ApiErrorCode;
    use plugin::page_terminal::{find, open};
    if state.read_only {
        return super::read_only_response();
    }
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    if !authorize(principal.as_deref(), Capability::NativeInteraction) {
        return super::api_error_with_code_header(
            ApiErrorCode::LocalOwnerRequired,
            "Only the Daemon's owner on its own machine can open a plugin's terminal view",
        );
    }
    let mut link = None;
    if let Some(wanted) = &body.link {
        let registry = plugin::registry();
        let page_plugin = match find(&registry, &id, &page_id) {
            Ok((plugin, _)) => plugin,
            Err(error) => return page_terminal_error(&id, error),
        };
        if !page_plugin.manifest.page_deep_link(&page_id)
            || !aoe_plugin_api::deep_link_value_ok(wanted)
        {
            return super::api_error_with_code_header(
                ApiErrorCode::PluginLinkInvalid,
                "This page can't open that link",
            );
        }
        let params = json!({ "page_id": page_id, "link": wanted });
        link = Some((page_plugin.manifest_hash.clone(), params));
    }
    let size = body.size.map(|s| (s.cols.get(), s.rows.get()));
    let plugin = id.clone();
    let opened = tokio::task::spawn_blocking(move || {
        open(&id, &page_id, size, body.restart, body.only_if_running)
    });
    let opened = match opened.await {
        Ok(Ok(opened)) => opened,
        Ok(Err(error)) => return page_terminal_error(&plugin, error),
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    };
    // Only now, and only for a program that runs: the plugin keeps the link for its view, and the next
    // open, which can be without a link, would show it. An update in between can have opened the view
    // of another manifest than the one the link was checked against.
    let link_refused = match link {
        Some((checked, params)) if opened.input_pane.is_some() => {
            opened.manifest_hash != checked
                || !hand_over_link(&state, &plugin, &checked, params).await
        }
        _ => false,
    };
    Json(PluginPageTerminal {
        tmux_session: opened.tmux_session,
        input_pane: opened.input_pane,
        status: if opened.created {
            crate::daemon::TerminalTargetStatus::Created
        } else {
            crate::daemon::TerminalTargetStatus::Exists
        },
        link_refused,
    })
    .into_response()
}

/// Gives the plugin the link for its terminal view. `manifest_hash` is of the manifest that takes it.
/// False when the worker doesn't confirm it.
async fn hand_over_link(
    state: &AppState,
    plugin_id: &str,
    manifest_hash: &str,
    params: serde_json::Value,
) -> bool {
    let Some(host) = &state.plugin_host else {
        return false;
    };
    let worker = WorkerRef {
        plugin_id,
        manifest_hash,
    };
    let method = "plugin.page.terminal_link";
    match host
        .request_worker(worker, method, params, LINK_TIMEOUT)
        .await
    {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(target: "plugin.host", plugin = plugin_id, %error, "plugin did not take the link for its terminal view");
            false
        }
    }
}

fn page_terminal_error(plugin: &str, error: plugin::page_terminal::OpenError) -> Response {
    use crate::daemon::ApiErrorCode;
    use plugin::page_terminal::OpenError;
    let code = match &error {
        OpenError::Unknown => ApiErrorCode::PluginTerminalNotFound,
        OpenError::Inactive => ApiErrorCode::PluginInactive,
        OpenError::NotRunning(_) => ApiErrorCode::SessionNotRunning,
        OpenError::Failed(e) => {
            tracing::warn!(target: "plugin.host", %plugin, "plugin terminal view failed: {e:#}");
            ApiErrorCode::PluginTerminalFailed
        }
    };
    super::api_error_with_code_header(code, format!("{error:#}"))
}

/// `POST /api/plugins/{id}/worker/restart`: reload plugins and replace the
/// worker after an update applied outside the Daemon, such as a TUI-local update.
pub async fn restart_plugin_worker(
    State(state): State<std::sync::Arc<AppState>>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = mutation_gate(&state, session.as_deref(), loopback.as_deref()).await {
        return resp;
    }
    let registry = match tokio::task::spawn_blocking(plugin::reload_registry).await {
        Ok(registry) => registry,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    };
    tracing::info!(target: "plugin.host", plugin = %id, "worker restart requested");
    if let Some(host) = state.plugin_host.clone() {
        host.restart_worker(&id, &registry).await;
    }
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

// Plugin lifecycle jobs: install, update, and uninstall.

use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
struct TrackedPluginJob {
    job: PluginJob,
    log_path: PathBuf,
    started: std::time::Instant,
}

/// Drop finished jobs and their log files older than this when a new job
/// starts. A dashboard polls a job for seconds to minutes; an hour is a wide
/// margin that bounds the in-memory map and the on-disk logs over a long-lived
/// daemon.
const FINISHED_JOB_TTL_SECS: i64 = 3600;

/// Jobs and status live only for this Daemon epoch; their log files survive restart.
pub struct PluginJobRegistry {
    jobs: Mutex<HashMap<String, TrackedPluginJob>>,
    /// At most one lifecycle mutation runs at a time. Config + lockfile writes
    /// and in-place tree mutations are not concurrency-safe, so a second start
    /// is rejected with 409 rather than queued (a queued mutation can go stale
    /// before it runs).
    active: AtomicBool,
}

impl Default for PluginJobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginJobRegistry {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            active: AtomicBool::new(false),
        }
    }

    /// Begin a job if no other lifecycle mutation is active. Returns the job id
    /// and its log path, or `None` if one is already running.
    fn begin(&self, kind: PluginJobKind, target: String) -> Option<(String, PathBuf)> {
        if self
            .active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return None;
        }
        let log_path = match plugin::plugins_dir() {
            Ok(dir) => dir
                .join("jobs")
                .join(format!("{}.log", uuid::Uuid::new_v4())),
            Err(_) => {
                self.active.store(false, Ordering::SeqCst);
                return None;
            }
        };
        let id = uuid::Uuid::new_v4().to_string();
        self.prune();
        let job = TrackedPluginJob {
            job: PluginJob {
                id: id.clone(),
                kind,
                target,
                status: PluginJobStatus::Running,
                started_at: crate::time::Timestamp::now().as_unix_secs(),
                finished_at: None,
            },
            log_path: log_path.clone(),
            started: std::time::Instant::now(),
        };
        self.jobs.lock().unwrap().insert(id.clone(), job);
        Some((id, log_path))
    }

    /// Mark a job done and release the single-active guard.
    fn finish(&self, id: &str, result: anyhow::Result<()>) {
        if let Some(tracked) = self.jobs.lock().unwrap().get_mut(id) {
            let duration_ms = tracked.started.elapsed().as_millis();
            let job = &mut tracked.job;
            job.finished_at = Some(crate::time::Timestamp::now().as_unix_secs());
            job.status = match result {
                Ok(()) => {
                    tracing::info!(target: "plugin.install", job_id = %id, kind = ?job.kind, target = %job.target, duration_ms, "plugin job finished");
                    PluginJobStatus::Succeeded
                }
                Err(e) => {
                    let error = crate::logging::redact(&format!("{e:#}"));
                    tracing::warn!(target: "plugin.install", job_id = %id, kind = ?job.kind, target = %job.target, duration_ms, %error, "plugin job finished");
                    PluginJobStatus::Failed { error }
                }
            };
        }
        self.active.store(false, Ordering::SeqCst);
    }

    fn get(&self, id: &str) -> Option<TrackedPluginJob> {
        self.jobs.lock().unwrap().get(id).cloned()
    }

    /// Drop finished jobs older than the TTL and remove their log files.
    fn prune(&self) {
        let cutoff = crate::time::Timestamp::now().as_unix_secs() - FINISHED_JOB_TTL_SECS;
        self.jobs.lock().unwrap().retain(|_, job| {
            let stale = job.job.finished_at.is_some_and(|t| t < cutoff);
            if stale {
                let _ = std::fs::remove_file(&job.log_path);
            }
            !stale
        });
    }
}

/// Admit one lifecycle job and spawn it on the Daemon's work queue, so a dropped request
/// cannot cancel the operation through its cleanup and reconciliation. Returns the job id, or
/// `None` when another lifecycle job already holds admission.
fn spawn_tracked_job<F, Fut>(
    state: std::sync::Arc<AppState>,
    kind: PluginJobKind,
    target: String,
    run: F,
) -> Option<String>
where
    F: FnOnce(OperationLog) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
{
    use futures_util::FutureExt;

    let (job_id, log_path) = state.plugin_jobs.begin(kind, target)?;
    let jobs = state.plugin_jobs.clone();
    let id = job_id.clone();
    state.runtime.work.spawn("server.plugin_job", async move {
        let result = std::panic::AssertUnwindSafe(async {
            let log = OperationLog::file(&log_path)?;
            run(log).await
        })
        .catch_unwind()
        .await;
        let result = match result {
            Ok(result) => result,
            Err(payload) => {
                jobs.finish(
                    &id,
                    Err(anyhow::anyhow!(
                        "Plugin job panicked; operation outcome unknown. Inspect current plugin state before submitting another job."
                    )),
                );
                std::panic::resume_unwind(payload);
            }
        };
        jobs.finish(&id, result);
    });
    Some(job_id)
}

/// Admit one lifecycle job; return its id while its work remains tracked.
async fn start_job<F, Fut>(
    state: std::sync::Arc<AppState>,
    kind: PluginJobKind,
    target: String,
    run: F,
) -> Response
where
    F: FnOnce(OperationLog) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
{
    match spawn_tracked_job(state, kind, target, run) {
        Some(job_id) => (StatusCode::ACCEPTED, Json(PluginJobAccepted { job_id })).into_response(),
        None => super::api_error_with_code_header(
            crate::daemon::ApiErrorCode::PluginJobActive,
            "Another plugin operation is already running",
        ),
    }
}

fn spawn_bundle_job(
    state: std::sync::Arc<AppState>,
    plugins: Vec<crate::session::cityhall_bundle::BundlePlugin>,
    approval: crate::session::cityhall_bundle::PluginApproval,
    report: crate::session::cityhall_bundle::ApplyReport,
    base: Option<crate::session::cityhall_bundle::CityHallBundle>,
    finished: Option<
        tokio::sync::oneshot::Sender<anyhow::Result<crate::session::cityhall_bundle::ApplyReport>>,
    >,
    auto_update_complete: Option<tokio::sync::oneshot::Receiver<()>>,
) -> bool {
    let task_state = state.clone();
    let mcp_state = state.clone();
    spawn_tracked_job(
        state,
        PluginJobKind::Install,
        "cityhall bundle".into(),
        move |log| async move {
            if let Some(rx) = auto_update_complete {
                let _ = rx.await;
            }
            let mut report = match base {
                Some(bundle) => match tokio::task::spawn_blocking({
                    let writing = mcp_state.acp_supervisor.mcp_write();
                    move || {
                        let _writing = writing;
                        crate::session::cityhall_bundle::apply_base(&bundle)
                    }
                })
                .await
                {
                    Ok(Ok(report)) => report,
                    Ok(Err(error)) => {
                        let message = format!("{error:#}");
                        if let Some(finished) = finished {
                            let _ = finished.send(Err(error));
                        }
                        return Err(anyhow::anyhow!("{message}"));
                    }
                    Err(error) => {
                        let error = anyhow::anyhow!("bundle apply task failed: {error}");
                        if let Some(finished) = finished {
                            let _ = finished.send(Err(anyhow::anyhow!("bundle apply task failed")));
                        }
                        return Err(error);
                    }
                },
                None => report,
            };
            crate::session::cityhall_bundle::apply_plugins(&plugins, approval, &mut report, &log)
                .await;
            if let Some(host) = task_state.plugin_host.clone() {
                host.reconcile(&crate::plugin::registry()).await;
            }
            let failures = report.failures.clone();
            if let Some(finished) = finished {
                let _ = finished.send(Ok(report));
            }
            if failures.is_empty() {
                Ok(())
            } else {
                Err(anyhow::anyhow!(failures.join("; ")))
            }
        },
    )
    .is_some()
}

/// Apply a bundle's non-plugin sections and its plugins under the plugin lifecycle admission.
/// Returns `false` when another plugin operation holds admission.
pub(crate) fn start_bundle_apply_job(
    state: std::sync::Arc<AppState>,
    bundle: crate::session::cityhall_bundle::CityHallBundle,
    approval: crate::session::cityhall_bundle::PluginApproval,
    finished: Option<
        tokio::sync::oneshot::Sender<anyhow::Result<crate::session::cityhall_bundle::ApplyReport>>,
    >,
) -> bool {
    let plugins = bundle.plugins.clone();
    spawn_bundle_job(
        state,
        plugins,
        approval,
        crate::session::cityhall_bundle::ApplyReport::default(),
        Some(bundle),
        finished,
        None,
    )
}

/// Provision a bundle's plugins under the plugin lifecycle admission, after the Daemon is ready.
/// Returns `false` when another plugin operation holds admission.
pub(crate) fn start_bundle_plugins_job(
    state: std::sync::Arc<AppState>,
    plugins: Vec<crate::session::cityhall_bundle::BundlePlugin>,
    approval: crate::session::cityhall_bundle::PluginApproval,
    report: crate::session::cityhall_bundle::ApplyReport,
    finished: Option<
        tokio::sync::oneshot::Sender<anyhow::Result<crate::session::cityhall_bundle::ApplyReport>>,
    >,
    auto_update_complete: Option<tokio::sync::oneshot::Receiver<()>>,
) -> bool {
    spawn_bundle_job(
        state,
        plugins,
        approval,
        report,
        None,
        finished,
        auto_update_complete,
    )
}

/// `POST /api/plugins/install/preview`: disclose a candidate before approval.
/// Local directories require a verified local peer. No build or grant runs here.
pub async fn preview_plugin_install(
    State(state): State<std::sync::Arc<AppState>>,
    principal: Option<axum::Extension<Principal>>,
    Json(body): Json<InstallPreviewBody>,
) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    // The marketplace / install flow is hidden and closed in CityHall.
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    if let Err(resp) = source_gate(&body.source, body.dev, principal.as_deref()) {
        return resp;
    }
    match plugin::install::preview_install(&body.source, body.dev).await {
        Ok(consent) => Json(consent).into_response(),
        Err(e) => preview_failure(e),
    }
}

fn preview_failure(error: anyhow::Error) -> Response {
    use plugin::install::ReservedNamespaceRefusal as Refusal;
    let already_installed = error.is::<plugin::install::PluginAlreadyInstalled>();
    let code = if already_installed {
        crate::daemon::ApiErrorCode::PluginAlreadyInstalled
    } else if plugin::install::is_fenced(&error) {
        crate::daemon::ApiErrorCode::PluginRecoveryRequired
    } else {
        match error.downcast_ref::<Refusal>() {
            Some(Refusal::Unlisted { .. }) => crate::daemon::ApiErrorCode::PluginReservedNamespace,
            Some(Refusal::UnpinnedVersion { .. }) => {
                crate::daemon::ApiErrorCode::PluginVersionUnpinned
            }
            Some(Refusal::TreeHashMismatch { .. }) => {
                crate::daemon::ApiErrorCode::PluginTreeHashMismatch
            }
            None => crate::daemon::ApiErrorCode::PluginPreviewFailed,
        }
    };
    let cause = crate::logging::redact(&format!("{error:#}"));
    if already_installed {
        tracing::debug!(target: "plugin.install", error = %cause, "plugin install refused");
    } else {
        tracing::warn!(target: "plugin.install", error = %cause, "plugin preview failed");
    }
    super::api_error_with_code_header(code, cause)
}

/// `POST /api/plugins/install`: apply a fingerprint-approved candidate.
/// Read-write and elevation are required; returns an observable lifecycle job.
pub async fn start_plugin_install(
    State(state): State<std::sync::Arc<AppState>>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
    Json(body): Json<StartInstallBody>,
) -> Response {
    if let Err(resp) = mutation_gate(&state, session.as_deref(), loopback.as_deref()).await {
        return resp;
    }
    if let Err(resp) = source_gate(&body.source, body.dev, loopback.as_deref()) {
        return resp;
    }
    let source = body.source;
    let fingerprint = body.expected_fingerprint;
    let host = state.plugin_host.clone();
    start_job(
        state,
        PluginJobKind::Install,
        source.clone(),
        move |log| async move {
            plugin::install::apply_install(&source, &fingerprint, body.dev, log).await?;
            if let Some(host) = host {
                host.reconcile(&plugin::registry()).await;
            }
            Ok(())
        },
    )
    .await
}

/// `POST /api/plugins/{id}/uninstall`: start a host-side uninstall job. Removes
/// the plugin's tree, config entry, and lockfile entry. Read-write + elevation;
/// returns a `job_id` to poll; `409` if another lifecycle job is running.
pub async fn start_plugin_uninstall(
    State(state): State<std::sync::Arc<AppState>>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = mutation_gate(&state, session.as_deref(), loopback.as_deref()).await {
        return resp;
    }
    let plugin_id = id.clone();
    let host = state.plugin_host.clone();
    start_job(state, PluginJobKind::Uninstall, id, move |log| async move {
        tokio::task::spawn_blocking(move || plugin::install::uninstall_logged(&plugin_id, &log))
            .await
            .map_err(|e| anyhow::anyhow!("uninstall task failed: {e}"))??;
        if let Some(host) = host {
            host.reconcile(&plugin::registry()).await;
        }
        Ok(())
    })
    .await
}

#[derive(Deserialize)]
pub struct JobLogQuery {
    /// Trailing lines to return; clamped to [1, 2000], default 200.
    pub tail: Option<usize>,
}

/// `GET /api/plugins/jobs/{job_id}`: a lifecycle job's status plus a bounded
/// tail of its host-side log. Polled by the dashboard progress modal. Reads job
/// state only, so no elevation; the global auth middleware still applies.
pub async fn plugin_job_status(
    State(state): State<std::sync::Arc<AppState>>,
    Path(job_id): Path<String>,
    Query(q): Query<JobLogQuery>,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let Some(tracked) = state.plugin_jobs.get(&job_id) else {
        return api_error(
            StatusCode::NOT_FOUND,
            "job_not_found",
            format!("No plugin job {job_id}"),
        );
    };
    let tail = q.tail.unwrap_or(200).clamp(1, 2000);
    let log_path = tracked.log_path;
    let path = log_path.display().to_string();
    let read = tokio::task::spawn_blocking(move || {
        crate::server::api::acp::read_log_tail(&log_path, tail)
    })
    .await;
    match read {
        Ok(Ok((lines, truncated, exists))) => Json(PluginJobResponse {
            job: tracked.job,
            log: PluginJobLog {
                path,
                exists,
                tail: crate::logging::redact(&lines.join("\n")),
                lines_returned: lines.len(),
                truncated,
            },
        })
        .into_response(),
        Ok(Err(e)) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "log_read_failed",
            format!("{e}"),
        ),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::install::UpdatePreview;
    use crate::session::{update_config, CapabilityGrant, Config, PluginConfig};
    use aoe_plugin_api::{PluginManifest, UiSlot};

    /// A tab loaded before a Daemon update still sends the fingerprint alone.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_update_is_declined_with_and_without_the_notice_fields() {
        let _home = crate::session::test_support::isolate_app_dir();
        update_config(|config| {
            config.plugins.insert(
                "acme.kit".into(),
                PluginConfig {
                    source: Some("gh:acme/kit".into()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        for (fingerprint, body) in [
            ("old", r#"{"fingerprint":"old"}"#),
            (
                "new",
                r#"{"fingerprint":"new","version":"2.0.0","source":"gh:acme/kit"}"#,
            ),
        ] {
            let body = Json(serde_json::from_str(body).unwrap());
            let id = Path("acme.kit".to_string());
            let response = dismiss_plugin_update(State(state.clone()), None, None, id, body).await;
            assert_eq!(response.status(), StatusCode::OK, "{fingerprint}");
            let config = Config::load().unwrap();
            let dismissed = config.plugins["acme.kit"].dismissed_update.as_deref();
            assert_eq!(dismissed, Some(fingerprint));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn panicked_job_finishes_and_allows_next_lifecycle_job() {
        async fn panic_during_poll() -> anyhow::Result<()> {
            panic!("private-panic-payload");
        }

        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        for during_poll in [false, true] {
            let response = start_job(
                state.clone(),
                PluginJobKind::Install,
                "acme.panic".into(),
                move |_| {
                    assert!(during_poll, "private-panic-payload");
                    panic_during_poll()
                },
            )
            .await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let accepted: PluginJobAccepted = decode(response).await;
            state.runtime.work.drain().await;
            let response: PluginJobResponse = decode(
                plugin_job_status(
                    State(state.clone()),
                    Path(accepted.job_id),
                    Query(JobLogQuery { tail: None }),
                )
                .await,
            )
            .await;
            let PluginJobStatus::Failed { error } = response.job.status else {
                panic!("panicked job did not finish: {:?}", response.job.status);
            };
            assert!(response.job.finished_at.is_some());
            assert!(!error.contains("private-panic-payload"));

            let response = start_job(
                state.clone(),
                PluginJobKind::Install,
                "acme.next".into(),
                |_| async { Ok(()) },
            )
            .await;
            let job = finish(&state, response).await;
            assert!(matches!(job.status, PluginJobStatus::Succeeded));
            state.runtime.work.drain().await;
        }

        let _reload = plugin::ReloadRegistryOnDrop;
        for boundary in ["stage", "install", "update"] {
            let _home = crate::session::test_support::isolate_app_dir();
            let source = tempfile::tempdir().unwrap();
            let manifest = source.path().join("aoe-plugin.toml");
            let base = "id = \"acme.blocking\"\nname = \"Blocking panic\"\nversion = \"1.0.0\"\napi_version = 2\n";
            std::fs::write(&manifest, base).unwrap();
            let input = source.path().display().to_string();
            let update = boundary == "update";
            let fingerprint = if update {
                plugin::install::install(&input, true, false).await.unwrap();
                std::fs::write(&manifest, base.replace("1.0.0", "2.0.0")).unwrap();
                match plugin::install::preview_update("acme.blocking", true)
                    .await
                    .unwrap()
                {
                    UpdatePreview::SafeUpdate { fingerprint, .. } => fingerprint,
                    UpdatePreview::ConsentRequired { consent, .. } => consent.fingerprint,
                    UpdatePreview::NoUpdate { .. } => panic!("fixture must update"),
                }
            } else {
                plugin::install::preview_install(&input, false)
                    .await
                    .unwrap()
                    .fingerprint
            };
            let root = crate::session::get_app_dir().unwrap();
            let plugins = plugin::plugins_dir().unwrap();
            let final_dir = plugins.join("acme.blocking");
            let before = serde_json::to_value(Config::load().unwrap().plugins).unwrap();
            let before_lock = std::fs::read(root.join("plugins.lock")).ok();
            let mut preparation = plugin::fetch::test_gate::install(
                &plugins,
                if boundary == "stage" {
                    "staging-ready"
                } else {
                    "source-prepared"
                },
            );
            let mut gate = if boundary == "stage" {
                plugin::fetch::test_gate::install(&manifest.canonicalize().unwrap(), "copy")
            } else {
                plugin::fetch::test_gate::install(&final_dir, "metadata-commit")
            };
            let state = crate::server::test_support::build_test_app_state(Vec::new());
            let response = start_job(
                state.clone(),
                if update {
                    PluginJobKind::Update
                } else {
                    PluginJobKind::Install
                },
                "acme.blocking".into(),
                move |log| async move {
                    if update {
                        plugin::install::apply_update("acme.blocking", Some(fingerprint), true, log)
                            .await
                    } else {
                        plugin::install::apply_install(&input, &fingerprint, false, log).await
                    }
                    .map(|_| ())
                },
            )
            .await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let accepted: PluginJobAccepted = decode(response).await;
            preparation.wait_for_preparation().await;
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut gate.entered)
                .await
                .unwrap()
                .unwrap();
            let staging = std::fs::read_dir(&plugins)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .as_encoded_bytes()
                        .starts_with(b".staging-")
                })
                .expect("accepted operation owns staging");
            gate.panic_on_release();
            state.runtime.work.drain().await;
            let response: PluginJobResponse = decode(
                plugin_job_status(
                    State(state.clone()),
                    Path(accepted.job_id),
                    Query(JobLogQuery { tail: None }),
                )
                .await,
            )
            .await;
            let PluginJobStatus::Failed { error } = response.job.status else {
                panic!("blocking panic did not fail its job");
            };
            assert!(
                !error.contains("private-panic-payload"),
                "{boundary}: {error}"
            );
            assert!(response.job.finished_at.is_some());
            let evidence = std::fs::read_to_string(root.join(".plugin-recovery-required"))
                .expect("blocking panic must persist recovery evidence");
            assert!(!evidence.contains("private-panic-payload"));
            assert!(
                staging.exists(),
                "{boundary}: staging was removed during unwind"
            );
            assert!(
                crate::session::try_acquire_storage_flock(&root, ".plugin-operation.lock")
                    .unwrap()
                    .is_none(),
                "{boundary}: mutation exclusion was released"
            );
            let retry = preview_failure(
                plugin::install::begin_operation()
                    .err()
                    .expect("a fenced Daemon refuses"),
            );
            assert_eq!(
                crate::daemon::ApiErrorCode::from_headers(retry.status(), retry.headers(), false),
                Some(crate::daemon::ApiErrorCode::PluginRecoveryRequired)
            );
            assert_eq!(
                serde_json::to_value(Config::load().unwrap().plugins).unwrap(),
                before
            );
            assert_eq!(std::fs::read(root.join("plugins.lock")).ok(), before_lock);
            if update {
                assert_eq!(
                    std::fs::read_to_string(plugins.join("acme.blocking.bak/aoe-plugin.toml"))
                        .unwrap(),
                    base
                );
            }
            let next = start_job(
                state.clone(),
                PluginJobKind::Uninstall,
                "acme.blocking".into(),
                |log| async move {
                    tokio::task::spawn_blocking(move || {
                        plugin::install::uninstall_logged("acme.blocking", &log)
                    })
                    .await?
                },
            )
            .await;
            assert_eq!(next.status(), StatusCode::ACCEPTED);
            let next = finish(&state, next).await;
            assert!(matches!(next.status, PluginJobStatus::Failed { .. }));
            assert_eq!(
                serde_json::to_value(Config::load().unwrap().plugins).unwrap(),
                before
            );
            state.runtime.work.drain().await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn malformed_preview_warns_with_redacted_cause_and_fixed_header() {
        use tracing::instrument::WithSubscriber;
        let _home = crate::session::test_support::isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("aoe-plugin.toml"),
            "id = [\"https://alice:private-password@example.test/?token=private-token\", \"ghp_privatebaretoken\"]\n").unwrap();
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(logs.reopen().unwrap())
            .finish();
        let response = preview_plugin_install(
            State(crate::server::test_support::build_test_app_state(Vec::new())),
            Some(axum::Extension(Principal::LocalPeer { uid: 1000 })),
            Json(InstallPreviewBody {
                source: source.path().display().to_string(),
                dev: false,
            }),
        )
        .with_subscriber(subscriber)
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
            Some(crate::daemon::ApiErrorCode::PluginPreviewFailed)
        );
        let warning = std::fs::read_to_string(logs.path()).unwrap();
        assert!(
            warning.contains("plugin.install") && warning.contains("[REDACTED]"),
            "{warning}"
        );
        for secret in [
            "alice",
            "private-password",
            "private-token",
            "ghp_privatebaretoken",
        ] {
            assert!(!warning.contains(secret), "{warning}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn failed_job_reports_actual_host_log_beyond_bounded_tail() {
        use std::io::Write;
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let response = start_job(
            state.clone(),
            PluginJobKind::Install,
            "acme.failure".into(),
            |log| async move {
                let OperationLog::File(mut file) = log else {
                    panic!("job requires a real log file")
                };
                writeln!(file, "early diagnostic sentinel")?;
                writeln!(file, "cloning https://user:hunter2@example.com/acme failed")?;
                for line in 0..250 {
                    writeln!(file, "later build output {line}")?;
                }
                writeln!(file, "build failed: token=hunter2")?;
                anyhow::bail!(
                    "git clone failed: authentication token=hunter2 rejected by https://user:hunter2@example.com/acme"
                );
            },
        )
        .await;
        let job = finish(&state, response).await;
        let PluginJobStatus::Failed { error } = &job.status else {
            panic!("job must fail: {:?}", job.status);
        };
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains("[REDACTED]"), "{error}");
        assert!(error.contains("git clone failed"), "{error}");
        let response: PluginJobResponse = decode(
            plugin_job_status(
                State(state.clone()),
                Path(job.id.clone()),
                Query(JobLogQuery { tail: Some(200) }),
            )
            .await,
        )
        .await;
        assert!(!response.log.tail.contains("early diagnostic sentinel"));
        assert!(response.log.tail.contains("later build output 249"));
        assert!(
            !response.log.tail.contains("hunter2"),
            "{}",
            response.log.tail
        );
        assert!(response.log.tail.contains("[REDACTED]"));
        let raw = std::fs::read_to_string(&response.log.path).unwrap();
        assert!(raw.contains("early diagnostic sentinel"));
        assert!(raw.contains("hunter2"));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn provider_call_endpoint_serves_only_active_declared_calls() {
        let _reload = plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        plugin::install_test_plugin(
            "acme.quiet",
            8,
            &["runtime.worker"],
            r#"["sh", "-c", "sleep 60"]"#,
        );
        plugin::reload_registry();
        let call = |state: &std::sync::Arc<AppState>, id: &str| {
            invoke_plugin_provider_call(
                State(state.clone()),
                Path((id.to_string(), "status".to_string())),
                Ok(Json(json!({}))),
            )
        };

        let no_host = crate::server::test_support::build_test_app_state(Vec::new());
        assert_eq!(
            call(&no_host, "acme.quiet").await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.plugin_host = Some(
                    plugin::host::PluginHost::new(
                        &crate::session::get_app_dir().unwrap(),
                        "default",
                        None,
                        state.runtime.work.clone(),
                    )
                    .unwrap(),
                );
            });
        for (id, code) in [
            ("acme.unknown", "provider_plugin_inactive"),
            ("acme.quiet", "provider_call_undeclared"),
        ] {
            let response = call(&state, id).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{id}");
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                code,
                "{id}"
            );
        }
    }

    #[cfg(unix)]
    /// Installs `acme.notes`, whose worker writes what it gets to `sent` and whose page `view` runs `terminal`.
    fn install_notes(sent: &std::path::Path, terminal: &str) {
        let script = r##"while IFS= read -r line; do
            printf '%s\n' "$line" >> "$1"
            id=${line#*\"id\":\"}; id=${id%%\"*}
            case "$line" in
                *notes.find*) answer='"result":{"total":7,"results":[{"title":"Cache","link":"n.1"},{}]}';;
                *n.refused*) answer='"error":{"code":1,"message":"no"}';;
                *) answer='"result":{}';;
            esac
            echo "{\"jsonrpc\":\"2.0\",\"id\":\"$id\",$answer}"
        done"##;
        let command = json!(["sh", "-c", script, "sh", sent.to_str().unwrap()]);
        let view = plugin::plugins_dir().unwrap().join("acme.notes/bin/view");
        std::fs::create_dir_all(view.parent().unwrap()).unwrap();
        std::fs::write(&view, "#!/bin/sh\nexec sleep 600\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&view, mode).unwrap();
        let page = |id: &str, extra: &str| {
            format!(
                "\n[[ui]]\nslot = \"page\"\nid = \"{id}\"\ntitle = \"Notes\"\nentry = \"x.html\"\n\
                 deep_link = true\nsearch = \"notes.find\"\n{extra}"
            )
        };
        plugin::install_test_plugin(
            "acme.notes",
            75,
            &["runtime.worker", "search.provide", "process.spawn"],
            &format!(
                "{command}\n\n[[provider_calls]]\nname = \"notes.find\"\n\n\
                 [[settings]]\nkey = \"more\"\ntype = \"bool\"\ndefault = true\n{}{}{}",
                page("notes", ""),
                page("off", "visible_when = \"more\"\n"),
                page("view", &format!("terminal = {terminal}\n")),
            ),
        );
    }

    #[cfg(unix)]
    /// The active plugin of [`install_notes`], and its running host.
    async fn notes_plugin(
        sent: &std::path::Path,
    ) -> (
        std::sync::Arc<AppState>,
        std::sync::Arc<plugin::host::PluginHost>,
    ) {
        install_notes(sent, "[\"bin/view\"]");
        let registry = plugin::reload_registry();
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                let dir = crate::session::get_app_dir().unwrap();
                let work = state.runtime.work.clone();
                state.plugin_host =
                    Some(plugin::host::PluginHost::new(&dir, "default", None, work).unwrap());
            });
        let host = state.plugin_host.clone().unwrap();
        host.start(&registry).await;
        // The time a slow machine takes to start it must not count in the tests.
        let worker = WorkerRef {
            plugin_id: "acme.notes",
            manifest_hash: &registry.get("acme.notes").unwrap().manifest_hash,
        };
        let limit = std::time::Duration::from_secs(30);
        let ready = host.request_worker(worker, "ready", json!({}), limit).await;
        ready.unwrap();
        std::fs::write(sent, "").unwrap();
        (state, host)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_search_asks_the_plugin_of_a_page_that_is_shown() {
        let _reload = plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let sent = tempfile::NamedTempFile::new().unwrap();
        let (state, host) = notes_plugin(sent.path()).await;
        let search = |state: &std::sync::Arc<AppState>, page: &str| {
            let q = " Cache ".to_string();
            let page = Path(("acme.notes".to_string(), page.to_string()));
            let query = axum::extract::Query(PageSearchQuery { q });
            search_plugin_page(State(state.clone()), page, query)
        };
        let cityhall = crate::server::test_support::build_test_app_state_cityhall(Vec::new());
        for (state, page, status) in [
            (&cityhall, "notes", StatusCode::FORBIDDEN),
            (&state, "other", StatusCode::NOT_FOUND),
        ] {
            assert_eq!(search(state, page).await.status(), status, "{page}");
        }
        // Off, and then in a file that can't be read, where its default must not count.
        let config = crate::session::get_app_dir().unwrap().join("config.toml");
        let mut text = std::fs::read_to_string(&config).unwrap_or_default();
        for (more, readable) in [
            ("\n[plugins.\"acme.notes\".settings]\nmore = false\n", true),
            ("broken =\n", false),
        ] {
            text.push_str(more);
            std::fs::write(&config, &text).unwrap();
            assert_eq!(crate::session::Config::load().is_ok(), readable);
            let hidden: serde_json::Value = decode(search(&state, "off").await).await;
            assert_eq!(hidden, json!({ "total": 0, "results": [] }));
        }
        let found: serde_json::Value = decode(search(&state, "notes").await).await;
        let results = json!([{ "title": "Cache", "link": "n.1" }]);
        assert_eq!(found, json!({ "total": 7, "results": results }));
        // One line: the hidden page's search never reached the plugin.
        let received = std::fs::read_to_string(sent.path()).unwrap();
        host.shutdown().await;
        let received: serde_json::Value = serde_json::from_str(&received).unwrap();
        let asked = json!({ "page_id": "notes", "query": "Cache", "limit": 50 });
        assert_eq!(received["params"], asked);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_plugin_gets_a_link_only_once_its_view_is_open() {
        crate::tmux::test_helpers::require_tmux!();
        let _reload = plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        let sent = tempfile::NamedTempFile::new().unwrap();
        let (state, host) = notes_plugin(sent.path()).await;
        let open = |page: &str, body: serde_json::Value| {
            let owner = Some(axum::Extension(Principal::LocalPeer { uid: 1000 }));
            let page = Path(("acme.notes".to_string(), page.to_string()));
            let body = Json(serde_json::from_value(body).unwrap());
            open_plugin_page_terminal(State(state.clone()), owner, page, body)
        };
        let received = || std::fs::read_to_string(sent.path()).unwrap();
        let no_view = open("notes", json!({ "link": "n.1" })).await.status();
        assert_eq!(no_view, StatusCode::NOT_FOUND);
        let bad = open("view", json!({ "link": "a/b" })).await;
        let code = crate::daemon::ApiErrorCode::from_headers(bad.status(), bad.headers(), true);
        assert_eq!(code, Some(crate::daemon::ApiErrorCode::PluginLinkInvalid));
        let ended = json!({ "link": "n.2", "only_if_running": true });
        assert_eq!(open("view", ended).await.status(), StatusCode::CONFLICT);
        {
            let gone = home.path().join("gone");
            let _no_tmux = crate::session::test_support::EnvGuard::set(&[("PATH", &gone)]);
            let refused = open("view", json!({ "link": "n.3" })).await.status();
            assert_eq!(refused, StatusCode::INTERNAL_SERVER_ERROR);
        }
        // Nothing of the refused opens is left for this one to show.
        let opened: PluginPageTerminal = decode(open("view", json!({})).await).await;
        let _view = crate::tmux::test_helpers::TmuxTestSession::from_name(&opened.tmux_session);
        assert_eq!(received(), "");

        let opened: PluginPageTerminal = decode(open("view", json!({ "link": "n.4" })).await).await;
        assert!(!opened.link_refused);
        let request: serde_json::Value = serde_json::from_str(&received()).unwrap();
        assert_eq!(request["method"], "plugin.page.terminal_link");
        assert_eq!(
            request["params"],
            json!({ "page_id": "view", "link": "n.4" })
        );
        let opened: PluginPageTerminal =
            decode(open("view", json!({ "link": "n.refused" })).await).await;
        host.shutdown().await;
        assert!(opened.link_refused);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_updated_plugin_gets_no_link_of_before_and_its_new_worker_another_name() {
        crate::tmux::test_helpers::require_tmux!();
        let _reload = plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let sent = tempfile::NamedTempFile::new().unwrap();
        let (state, host) = notes_plugin(sent.path()).await;
        let named = async || {
            let headers = axum::http::HeaderMap::new();
            let answer = plugin_ui_state(State(state.clone()), None, headers).await;
            let body: serde_json::Value = decode(answer).await;
            let mut pages = body["pages"].as_array().unwrap().iter();
            let page = pages
                .find(|page| page["plugin_id"] == "acme.notes")
                .unwrap();
            page["search_worker"].as_str().map(str::to_owned)
        };
        let old = named().await;
        assert!(old.is_some());

        // The update is on disk, and the Daemon has not read it yet.
        install_notes(sent.path(), "[\"bin/view\", \"new\"]");
        let owner = Some(axum::Extension(Principal::LocalPeer { uid: 1000 }));
        let page = Path(("acme.notes".to_string(), "view".to_string()));
        let body = Json(serde_json::from_value(json!({ "link": "n.1" })).unwrap());
        let answer = open_plugin_page_terminal(State(state.clone()), owner, page, body).await;
        let opened: PluginPageTerminal = decode(answer).await;
        let _view = crate::tmux::test_helpers::TmuxTestSession::from_name(&opened.tmux_session);
        assert!(opened.link_refused);
        assert_eq!(std::fs::read_to_string(sent.path()).unwrap(), "");

        // Until the old worker is replaced, nobody can answer for the new version.
        let registry = plugin::reload_registry();
        assert_eq!(named().await, None);
        host.restart_worker("acme.notes", &registry).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let new = loop {
            let name = named().await;
            if name.is_some() || tokio::time::Instant::now() > deadline {
                break name;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        host.shutdown().await;
        assert!(new.is_some());
        assert_ne!(new, old);
    }

    #[cfg(unix)]
    async fn decode<T: serde::de::DeserializeOwned>(response: Response) -> T {
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap_or_else(|error| {
            panic!(
                "cannot decode plugin response ({status}): {error}; body: {}",
                String::from_utf8_lossy(&body)
            )
        })
    }

    #[cfg(unix)]
    async fn finish(state: &AppState, response: Response) -> PluginJob {
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let accepted: PluginJobAccepted = decode(response).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let job = state.plugin_jobs.get(&accepted.job_id).unwrap().job;
                if !matches!(job.status, PluginJobStatus::Running) {
                    return job;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }

    #[cfg(unix)]
    async fn succeed(state: &AppState, response: Response) {
        let status = finish(state, response).await.status;
        assert!(matches!(status, PluginJobStatus::Succeeded), "{status:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn local_plugin_jobs_pin_consent_and_preserve_dev_source() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let input = source.path().to_str().unwrap();
        let manifest = source.path().join("aoe-plugin.toml");
        let effects = tempfile::tempdir().unwrap();
        let built = effects.path().join("built");
        let node = plugin::write_fake_node(effects.path(), "node");
        std::fs::write(
            &node,
            "#!/bin/sh\nprintf x >> \"$0.calls\"\nprintf '22.21.0\\n'\n",
        )
        .unwrap();
        let node_calls = effects.path().join("node.calls");
        let _node_env = crate::session::test_support::EnvGuard::set(&[("AOE_ACP_NODE", &node)]);
        let write = |version, build: bool| {
            let runtime = if build {
                format!("capabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"command\"\ncommand = [\"sh\"]\nsystem = true\n[[runtime.build]]\ncommand = [\"touch\", {}]\n", serde_json::to_string(built.to_str().unwrap()).unwrap())
            } else {
                String::new()
            };
            std::fs::write(&manifest, format!(
                "id = \"aoe.dev-fixture\"\nname = \"Fixture\"\nversion = \"{version}\"\napi_version = 2\n{runtime}"
            )).unwrap();
        };
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let peer = Some(axum::Extension(Principal::LocalPeer { uid: 1000 }));
        let preview = |state| {
            preview_plugin_install(
                State(state),
                peer,
                Json(InstallPreviewBody {
                    source: input.into(),
                    dev: true,
                }),
            )
        };
        let installed = plugin::plugins_dir().unwrap().join("aoe.dev-fixture");
        write("1.0.0", true);
        let response = preview(state.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let consent: plugin::install::InstallConsent = decode(response).await;
        assert_eq!(consent.capabilities, ["runtime.worker"]);
        assert!(!built.exists());
        assert!(!node_calls.exists());
        assert!(!installed.exists());
        assert!(!Config::load()
            .unwrap()
            .plugins
            .contains_key("aoe.dev-fixture"));

        write("2.0.0", true);
        let response = start_plugin_install(
            State(state.clone()),
            None,
            peer,
            Json(StartInstallBody {
                source: input.into(),
                dev: true,
                expected_fingerprint: consent.fingerprint,
            }),
        )
        .await;
        let job = finish(&state, response).await;
        let PluginJobStatus::Failed { error } = job.status else {
            panic!("changed source must fail: {:?}", job.status);
        };
        assert!(error.contains("changed since it was shown"), "{error}");
        assert!(!installed.exists());
        assert!(!built.exists());
        assert!(!node_calls.exists());
        assert!(!Config::load()
            .unwrap()
            .plugins
            .contains_key("aoe.dev-fixture"));

        let response = preview(state.clone()).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{:?}",
            decode::<serde_json::Value>(response).await
        );
        let consent: plugin::install::InstallConsent = decode(response).await;
        let response = start_plugin_install(
            State(state.clone()),
            None,
            peer,
            Json(StartInstallBody {
                source: input.into(),
                dev: true,
                expected_fingerprint: consent.fingerprint,
            }),
        )
        .await;
        succeed(&state, response).await;
        assert!(built.exists());
        assert!(node_calls.exists());
        let before = Config::load().unwrap().plugins["aoe.dev-fixture"].clone();
        let calls = std::fs::read(&node_calls).unwrap();
        let response = preview(state.clone()).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false,),
            Some(crate::daemon::ApiErrorCode::PluginAlreadyInstalled),
        );
        assert_eq!(Config::load().unwrap().plugins["aoe.dev-fixture"], before);
        assert_eq!(std::fs::read(&node_calls).unwrap(), calls);
        let entry = Config::load().unwrap().plugins["aoe.dev-fixture"].clone();
        assert!(entry.dev);
        assert!(entry.grant.is_some());
        let recorded_source = entry.source.unwrap();
        assert_eq!(
            std::fs::canonicalize(&recorded_source).unwrap(),
            source.path().canonicalize().unwrap()
        );

        write("3.0.0", false);
        let response =
            plugin_update_preview(State(state.clone()), peer, Path("aoe.dev-fixture".into())).await;
        let preview: plugin::install::UpdatePreview = decode(response).await;
        let fingerprint = match preview {
            plugin::install::UpdatePreview::SafeUpdate { fingerprint, .. } => fingerprint,
            other => panic!("unexpected preview: {other:?}"),
        };
        let response = apply_plugin_update(
            State(state.clone()),
            None,
            peer,
            Path("aoe.dev-fixture".into()),
            Json(ApplyUpdateBody {
                expected_fingerprint: Some(fingerprint),
            }),
        )
        .await;
        succeed(&state, response).await;
        let entry = Config::load().unwrap().plugins["aoe.dev-fixture"].clone();
        assert_eq!(entry.source, Some(recorded_source));
        assert!(entry.dev);
        let locked = plugin::lockfile::Lockfile::load().unwrap();
        let locked = locked.get("aoe.dev-fixture").unwrap();
        assert_eq!(locked.version, "3.0.0");
        let list: serde_json::Value = decode(list_plugins(State(state.clone())).await).await;
        let listed = list["plugins"].as_array().unwrap().iter();
        let revisions: Vec<_> = listed
            .filter(|p| p["id"] == "aoe.dev-fixture")
            .map(|p| p["revision"].as_str())
            .collect();
        assert_eq!(revisions, [Some(locked.tree_hash.as_str())]);
        let response = start_plugin_uninstall(
            State(state.clone()),
            None,
            peer,
            Path("aoe.dev-fixture".into()),
        )
        .await;
        succeed(&state, response).await;
        assert!(!installed.exists());
        assert!(!Config::load()
            .unwrap()
            .plugins
            .contains_key("aoe.dev-fixture"));
        state.runtime.work.drain().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn lifecycle_jobs_start_and_stop_live_workers() {
        use futures_util::FutureExt;

        let _reload = plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let effects = tempfile::tempdir().unwrap();
        let pid_file = effects.path().join("worker-pid");
        let receipt = effects.path().join("notification");
        let command = serde_json::to_string(&[
            "sh",
            "-c",
            "printf '%s' $$ > \"$1\"; while IFS= read -r line; do printf received > \"$2\"; done",
            "worker-fixture",
            pid_file.to_str().unwrap(),
            receipt.to_str().unwrap(),
        ])
        .unwrap();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            format!(
                "id = \"acme.live\"\nname = \"Live worker\"\nversion = \"1.0.0\"\napi_version = 2\ncapabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"command\"\ncommand = {command}\nsystem = true\n"
            ),
        )
        .unwrap();
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.plugin_host = Some(
                    plugin::host::PluginHost::new(
                        &crate::session::get_app_dir().unwrap(),
                        "default",
                        None,
                        state.runtime.work.clone(),
                    )
                    .unwrap(),
                );
            });
        let host = state.plugin_host.as_ref().unwrap();
        let peer = Some(axum::Extension(Principal::LocalPeer { uid: 1000 }));
        let outcome = std::panic::AssertUnwindSafe(async {
            let consent: plugin::install::InstallConsent = decode(
                preview_plugin_install(
                    State(state.clone()),
                    peer,
                    Json(InstallPreviewBody {
                        source: source.path().to_str().unwrap().into(),
                        dev: false,
                    }),
                )
                .await,
            )
            .await;
            assert!(!pid_file.exists());
            let response = start_plugin_install(
                State(state.clone()),
                None,
                peer,
                Json(StartInstallBody {
                    source: source.path().to_str().unwrap().into(),
                    dev: false,
                    expected_fingerprint: consent.fingerprint,
                }),
            )
            .await;
            assert!(matches!(
                finish(&state, response).await.status,
                PluginJobStatus::Succeeded
            ));
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !host
                    .notify_worker("acme.live", "fixture.ping", json!({}))
                    .await
                {
                    tokio::task::yield_now().await;
                }
                while !receipt.exists() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let pid = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
            assert!(crate::process::worker::is_process_group_alive(pid));
            let response =
                start_plugin_uninstall(State(state.clone()), None, peer, Path("acme.live".into()))
                    .await;
            assert!(matches!(
                finish(&state, response).await.status,
                PluginJobStatus::Succeeded
            ));
            assert!(
                !host
                    .notify_worker("acme.live", "fixture.ping", json!({}))
                    .await
            );
            assert!(!crate::process::worker::is_process_group_alive(pid));
        })
        .catch_unwind()
        .await;
        host.shutdown().await;
        state.runtime.work.drain().await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[cfg(unix)]
    fn gh_plugin_fixture(base: &std::path::Path, owner_repo: &str, id: &str) -> String {
        let repo = base.join(format!("{owner_repo}.git"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("aoe-plugin.toml"),
            format!("id = \"{id}\"\nname = \"Fixture\"\nversion = \"1.0.0\"\napi_version = 2\n"),
        )
        .unwrap();
        for args in [
            ["init", "--initial-branch=main"].as_slice(),
            ["add", "aoe-plugin.toml"].as_slice(),
            [
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "-m",
                "fixture",
            ]
            .as_slice(),
        ] {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn bundle_plugin_job_holds_admission_and_settles_after_disconnect() {
        let _reload = plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let repo_base = tempfile::tempdir().unwrap();
        let _git_paths = crate::session::test_support::EnvGuard::unset(&[
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_TEMPLATE_DIR",
        ]);
        let clone_base = format!("file://{}", repo_base.path().display());
        let _git = crate::session::test_support::EnvGuard::set(&[
            ("AOE_GITHUB_CLONE_BASE", clone_base.as_str()),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        let sha = gh_plugin_fixture(repo_base.path(), "acme/bundle", "acme.bundle");
        let source = format!("gh:acme/bundle@{sha}");
        let final_dir = plugin::plugins_dir().unwrap().join("acme.bundle");
        let mut gate = plugin::fetch::test_gate::install(&final_dir, "metadata-commit");
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let bundle = crate::session::cityhall_bundle::CityHallBundle {
            schema_version: 3,
            plugins: vec![crate::session::cityhall_bundle::BundlePlugin {
                source: source.clone(),
            }],
            ..Default::default()
        };
        let (sender, receiver) = tokio::sync::oneshot::channel();
        assert!(start_bundle_apply_job(
            state.clone(),
            bundle.clone(),
            crate::session::cityhall_bundle::PluginApproval::Publisher,
            Some(sender),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(30), &mut gate.entered)
            .await
            .unwrap()
            .unwrap();

        assert!(
            !start_bundle_apply_job(
                state.clone(),
                bundle,
                crate::session::cityhall_bundle::PluginApproval::Publisher,
                None,
            ),
            "a second bundle apply must not overlap the admitted operation"
        );
        let other = start_job(
            state.clone(),
            PluginJobKind::Uninstall,
            "acme.other".into(),
            |_| async { Ok(()) },
        )
        .await;
        assert_eq!(other.status(), StatusCode::CONFLICT);
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(other.status(), other.headers(), false),
            Some(crate::daemon::ApiErrorCode::PluginJobActive)
        );

        // The request never observes the result; the job must still settle through cleanup.
        drop(receiver);
        gate.release();
        state.runtime.work.drain().await;
        let job = state
            .plugin_jobs
            .jobs
            .lock()
            .unwrap()
            .values()
            .next()
            .expect("bundle job was admitted")
            .job
            .clone();
        assert!(
            matches!(job.status, PluginJobStatus::Succeeded),
            "{:?}",
            job.status
        );
        assert!(job.finished_at.is_some());
        assert!(final_dir.join("aoe-plugin.toml").is_file());
        assert!(Config::load().unwrap().plugins["acme.bundle"]
            .grant
            .is_some());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_sources_require_owner_authority_and_mutation_policy() {
        let _home = crate::session::test_support::isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let input = source.path().to_str().unwrap();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            "id = \"acme.local\"\nname = \"Local\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        let owner = Some(axum::Extension(Principal::LocalPeer { uid: 1000 }));
        let token = Some(axum::Extension(Principal::TokenHolder));
        let device = Some(axum::Extension(Principal::Device));
        let normal = crate::server::test_support::build_test_app_state(Vec::new());
        let read_only =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |s| {
                s.read_only = true
            });
        let cityhall = crate::server::test_support::build_test_app_state_cityhall(Vec::new());
        for (state, peer) in [
            (normal.clone(), None),
            (normal.clone(), token),
            (normal.clone(), device),
            (read_only.clone(), owner),
            (cityhall.clone(), owner),
        ] {
            let response = preview_plugin_install(
                State(state.clone()),
                peer,
                Json(InstallPreviewBody {
                    source: input.into(),
                    dev: false,
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            let response = start_plugin_install(
                State(state.clone()),
                None,
                peer,
                Json(StartInstallBody {
                    source: input.into(),
                    dev: true,
                    expected_fingerprint: "unapproved".into(),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(state.plugin_jobs.jobs.lock().unwrap().is_empty());
        }
        for response in [
            preview_plugin_install(
                State(normal.clone()),
                owner,
                Json(InstallPreviewBody {
                    source: source.path().join("missing").to_str().unwrap().into(),
                    dev: false,
                }),
            )
            .await,
            plugin_update_preview(State(normal.clone()), owner, Path("acme.missing".into())).await,
        ] {
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(
                crate::daemon::ApiErrorCode::from_headers(
                    response.status(),
                    response.headers(),
                    false,
                ),
                Some(crate::daemon::ApiErrorCode::PluginPreviewFailed),
            );
        }
        crate::session::update_config(|config| {
            config.plugins.insert(
                "acme.local".into(),
                PluginConfig {
                    source: Some(input.into()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        for peer in [None, token, device] {
            let response =
                plugin_update_preview(State(normal.clone()), peer, Path("acme.local".into())).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(
                crate::daemon::ApiErrorCode::from_headers(
                    response.status(),
                    response.headers(),
                    false
                ),
                Some(crate::daemon::ApiErrorCode::LocalPluginSourceRequired),
            );
            let response = apply_plugin_update(
                State(normal.clone()),
                None,
                peer,
                Path("acme.local".into()),
                Json(ApplyUpdateBody {
                    expected_fingerprint: Some("unapproved".into()),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        assert!(plugin::install::preview_update("acme.local", false)
            .await
            .is_err());
        assert!(
            plugin::install::apply_update("acme.local", None, false, OperationLog::Inherit)
                .await
                .is_err()
        );
        assert!(normal.plugin_jobs.jobs.lock().unwrap().is_empty());
        assert!(!plugin::plugins_dir().unwrap().join("acme.local").exists());
        let (running, _) = normal
            .plugin_jobs
            .begin(PluginJobKind::Install, "fixture".into())
            .unwrap();
        let response = start_plugin_uninstall(
            State(normal.clone()),
            None,
            owner,
            Path("acme.local".into()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false,),
            Some(crate::daemon::ApiErrorCode::PluginJobActive),
        );
        normal.plugin_jobs.finish(&running, Ok(()));
        for state in [normal, read_only, cityhall] {
            state.runtime.work.drain().await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn only_the_local_owner_may_open_a_page_terminal() {
        let _home = crate::session::test_support::isolate_app_dir();
        let normal = crate::server::test_support::build_test_app_state(Vec::new());
        let cityhall = crate::server::test_support::build_test_app_state_cityhall(Vec::new());
        let owner = Some(Principal::LocalPeer { uid: 1000 });
        for (state, principal, status, error) in [
            (&normal, None, 403, "local_owner_required"),
            (
                &normal,
                Some(Principal::Device),
                403,
                "local_owner_required",
            ),
            (
                &normal,
                Some(Principal::TokenHolder),
                403,
                "local_owner_required",
            ),
            (&cityhall, owner, 403, "cityhall_mode"),
            (&normal, owner, 404, "plugin_terminal_not_found"),
        ] {
            let response = open_plugin_page_terminal(
                State(state.clone()),
                principal.map(axum::Extension),
                Path(("acme.board".into(), "board".into())),
                Json(PluginPageTerminalBody {
                    size: None,
                    restart: false,
                    only_if_running: false,
                    link: None,
                }),
            )
            .await;
            assert_eq!(response.status().as_u16(), status, "{principal:?}");
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                error,
                "{principal:?}"
            );
            let body: serde_json::Value = decode(response).await;
            assert_eq!(body["error"], error, "{principal:?}");
        }
    }

    #[test]
    fn resolve_plugin_file_confines_to_the_install_dir() {
        use aoe_plugin_api::{page_entry_path_ok, screenshot_path_ok};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("plugin");
        std::fs::create_dir_all(dir.join("dist")).unwrap();
        for file in [
            "plugin/icon.png",
            "plugin/icon.svg",
            "plugin/dist/page.html",
            "secret.png",
            "secret.html",
        ] {
            std::fs::write(root.path().join(file), b"x").unwrap();
        }
        std::os::unix::fs::symlink(root.path().join("secret.png"), dir.join("link.png")).unwrap();
        std::os::unix::fs::symlink(root.path().join("secret.html"), dir.join("link.html")).unwrap();
        let canon = dir.canonicalize().unwrap();
        assert_eq!(
            resolve_plugin_file(&dir, "icon.png", screenshot_path_ok),
            Some(canon.join("icon.png"))
        );
        assert_eq!(
            resolve_plugin_file(&dir, "dist/page.html", page_entry_path_ok),
            Some(canon.join("dist/page.html"))
        );
        // Each bad path trips one guard alone: shape, symlink escape or absence.
        let cases: [(&str, fn(&str) -> bool); 9] = [
            ("../secret.png", screenshot_path_ok),
            ("/etc/passwd.png", screenshot_path_ok),
            ("icon.svg", screenshot_path_ok),
            ("link.png", screenshot_path_ok),
            ("missing.png", screenshot_path_ok),
            ("../secret.html", page_entry_path_ok),
            ("link.html", page_entry_path_ok),
            ("icon.png", page_entry_path_ok),
            ("missing.html", page_entry_path_ok),
        ];
        for (bad, shape_ok) in cases {
            assert!(
                resolve_plugin_file(&dir, bad, shape_ok).is_none(),
                "{bad:?} should not resolve"
            );
        }
    }

    #[test]
    fn stamp_origin_overwrites_client_value_per_principal() {
        for (principal, expected) in [
            (Some(Principal::Device), "dashboard"),
            (Some(Principal::LocalPeer { uid: 1000 }), "socket"),
            (Some(Principal::TokenHolder), "token"),
            (None, "token"),
        ] {
            for mut params in [json!({ "origin": "dashboard", "k": 1 }), json!(null)] {
                assert!(stamp_origin(&mut params, principal.as_ref()));
                assert_eq!(params["origin"], expected, "{principal:?}");
            }
        }
        let mut params = json!([1]);
        assert!(!stamp_origin(&mut params, None));
    }

    #[tokio::test]
    async fn only_the_plugin_page_relaxes_the_global_frame_policy() {
        use tower::ServiceExt;
        let app = axum::Router::new()
            .route(
                "/page",
                axum::routing::get(|| async {
                    plugin_page_response_with(
                        b"<p>hi</p>".to_vec(),
                        &plugin_page_csp(false, None, false),
                    )
                }),
            )
            .route(
                "/page-with-both",
                axum::routing::get(|| async {
                    plugin_page_response_with(
                        b"<p>hi</p>".to_vec(),
                        &plugin_page_csp(true, None, true),
                    )
                }),
            )
            .route("/other", axum::routing::get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(
                crate::server::access::security_headers,
            ));
        let cases = [
            (
                "/page",
                "sandbox allow-scripts allow-downloads; default-src 'none'; script-src 'unsafe-inline'; \
                 style-src 'unsafe-inline'; img-src data: blob:; media-src data: blob:; \
                 connect-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'",
                "SAMEORIGIN",
            ),
            (
                "/page-with-both",
                "sandbox allow-scripts allow-downloads allow-popups allow-popups-to-escape-sandbox; \
                 default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                 img-src https: data: blob:; media-src data: blob:; connect-src 'none'; form-action 'none'; \
                 base-uri 'none'; frame-ancestors 'self'",
                "SAMEORIGIN",
            ),
            ("/other", crate::server::access::CSP, "DENY"),
        ];
        for (path, csp, frame_options) in cases {
            let req = axum::http::Request::get(path)
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let header = |name| resp.headers().get(name).unwrap().to_str().unwrap();
            assert_eq!(header("content-security-policy"), csp, "{path}");
            assert_eq!(header("x-frame-options"), frame_options, "{path}");
        }
        let req = axum::http::Request::get("/page")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let header = |name| resp.headers().get(name).unwrap().to_str().unwrap();
        assert_eq!(header("content-type"), "text/html; charset=utf-8");
        assert_eq!(header("cache-control"), "private, no-store");
    }

    #[cfg(feature = "web")]
    #[test]
    fn page_bridge_script_tag_is_inlined_and_other_srcs_stay() {
        let cases = [
            "<script src=\"/plugin-page-bridge.js\"></script>",
            "<script src='/plugin-page-bridge.js'></script>",
            "<SCRIPT src=\"/plugin-page-bridge.js\"></SCRIPT>",
            "<script src=/plugin-page-bridge.js></script>",
            "<script src= /plugin-page-bridge.js></script>",
            "<script src=\"/plugin-page-bridge.js\" data-label=\">\"></script>",
            "<script data-label='>' SRC = '/plugin-page-bridge.js' defer>\n</script >",
        ];
        for html in cases {
            let mut bytes = html.as_bytes().to_vec();
            inline_page_bridge(&mut bytes);
            let text = String::from_utf8(bytes).unwrap();
            assert!(
                text.contains("aoePageBridge"),
                "{html} -> {}",
                text.chars().take(120).collect::<String>()
            );
            assert!(!text.contains("plugin-page-bridge.js"), "{html}");
            assert!(text.starts_with("<script>"), "{html}");
            assert!(text.ends_with("</script>"), "{html}");
        }
        let after = [
            // A comment opener inside an earlier script is text.
            "<script>'<!--'</script>",
            // A title ends with its slash inside an SVG.
            "<svg><title/><path d='M0 0'/></svg>",
            "<svg><svg-icon></svg-icon><title/></svg>",
            // But a script in a `foreignObject` does not.
            "<svg><foreignObject><script src=/plugin-page-bridge.js /></script></foreignObject></svg>",
        ];
        for before in after {
            let mut bytes =
                format!("{before}<script src=/plugin-page-bridge.js></script>").into_bytes();
            inline_page_bridge(&mut bytes);
            let text = String::from_utf8(bytes).unwrap();
            assert!(!text.contains("plugin-page-bridge.js"), "{before}");
        }

        let stays = [
            b"<script src=\"http://127.0.0.1/plugin-page-bridge.js\"></script>".to_vec(),
            b"<script src=/plugin-page-bridge.js.evil></script>".to_vec(),
            b"<script src=/plugin-page-bridge.js/v2></script>".to_vec(),
            b"<script src=\"https://evil.test/plugin-page-bridge.js\"></script><p>hi</p>".to_vec(),
            b"<!-- <script src=\"/plugin-page-bridge.js\"></script> --><p>keep</p>".to_vec(),
            b"<script data-note=\"src='/plugin-page-bridge.js'\"></script>".to_vec(),
            b"<script data-src=\"/plugin-page-bridge.js\"></script>".to_vec(),
            b"<script src=\"/a.js\" src=\"/plugin-page-bridge.js\"></script>".to_vec(),
            b"<script>const tag = '<script src=\"/plugin-page-bridge.js\">';</script>".to_vec(),
            b"<p title='<script src=\"/plugin-page-bridge.js\"></script>'>keep</p>".to_vec(),
            b"<svg></svg><title/><script src=/plugin-page-bridge.js></script></title>".to_vec(),
            b"<p title='<script src=\"/plugin-page-bridge.js\"></script>".to_vec(),
            "<p>\u{e9}<é</p><script src=\"/plugin-page-bridge.js"
                .as_bytes()
                .to_vec(),
        ];
        for original in stays {
            let mut bytes = original.clone();
            inline_page_bridge(&mut bytes);
            assert_eq!(bytes, original);
        }
    }

    #[tokio::test]
    async fn plugin_page_refuses_query_strings_and_non_frame_loads() {
        use tower::ServiceExt;
        let state = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some("secret-token".to_string()),
        );
        let app = crate::server::test_support::build_router_for_test(state);
        let cookie = Some("aoe_token=secret-token");
        let frame = Some("iframe");
        // NOT_FOUND means every guard passed and only the plugin is unknown.
        let cases = [
            ("?token=secret-token", None, frame, StatusCode::BAD_REQUEST),
            (
                "?token=secret-token",
                cookie,
                frame,
                StatusCode::BAD_REQUEST,
            ),
            ("", cookie, frame, StatusCode::NOT_FOUND),
            ("", cookie, Some("document"), StatusCode::FORBIDDEN),
            // Plain HTTP by LAN IP: no `Sec-Fetch-*` at all.
            ("", cookie, None, StatusCode::NOT_FOUND),
            ("?token=secret-token", cookie, None, StatusCode::BAD_REQUEST),
            ("?token=wrong", None, frame, StatusCode::UNAUTHORIZED),
        ];
        for (query, cookie, dest, want) in cases {
            let mut req =
                axum::http::Request::get(format!("/api/plugins/acme.absent/pages/board{query}"))
                    .header("host", "127.0.0.1");
            if let Some(c) = cookie {
                req = req.header("cookie", c);
            }
            if let Some(d) = dest {
                req = req.header("sec-fetch-dest", d);
            }
            let mut req = req.body(axum::body::Body::empty()).unwrap();
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [203, 0, 113, 7],
                    5555,
                ))));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                want,
                "{query} cookie={cookie:?} dest={dest:?}"
            );
        }
    }

    struct AppDirEnvGuard {
        // Field drop order is load-bearing: `_env` restores HOME / XDG /
        // USERPROFILE and releases the shared env lock first, then `_reload`
        // reloads the registry against the restored dirs, then `_temp` deletes
        // the tempdir (#2864, #2600).
        _env: crate::session::test_support::EnvGuard,
        _reload: crate::plugin::ReloadRegistryOnDrop,
        _temp: tempfile::TempDir,
    }

    impl AppDirEnvGuard {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let env = crate::session::test_support::EnvGuard::set(&[
                ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
                ("HOME", temp.path().to_path_buf()),
                ("USERPROFILE", temp.path().to_path_buf()),
            ]);
            crate::plugin::reload_registry();
            Self {
                _env: env,
                _reload: crate::plugin::ReloadRegistryOnDrop,
                _temp: temp,
            }
        }
    }

    fn write_plugin_manifest(dir_name: &str, id: &str, capabilities: &[&str]) -> String {
        let capabilities = capabilities
            .iter()
            .map(|cap| format!("{cap:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        let manifest = format!(
            r#"
id = "{id}"
name = "Test Plugin"
version = "1.0.0"
api_version = 8
capabilities = [{capabilities}]

[[ui]]
slot = "composer-action"
id = "voice"
"#
        );
        let dir = crate::plugin::plugins_dir()
            .expect("plugins dir")
            .join(dir_name);
        std::fs::create_dir_all(&dir).expect("create plugin dir");
        std::fs::write(dir.join("aoe-plugin.toml"), &manifest).expect("write manifest");
        PluginManifest::hash_bytes(manifest.as_bytes())
    }

    /// Install each `(id, granted)` plugin declaring `pages`, each served as `<p>{id}</p>`.
    fn install_page_plugins(plugins: &[(&str, bool)], pages: &[&str]) {
        install_pages(plugins, pages, 16, "");
    }

    fn install_pages(plugins: &[(&str, bool)], pages: &[&str], api: u32, page_keys: &str) {
        let mut config = Config::default();
        for &(id, granted) in plugins {
            let mut manifest = format!(
                "id = \"{id}\"\nname = \"Board\"\nversion = \"1.0.0\"\napi_version = {api}\n"
            );
            let dir = crate::plugin::plugins_dir().unwrap().join(id);
            std::fs::create_dir_all(dir.join("dist")).unwrap();
            for page in pages {
                manifest.push_str(&format!(
                    "\n[[ui]]\nslot = \"page\"\nid = \"{page}\"\ntitle = \"Board\"\nentry = \"dist/{page}.html\"\n{page_keys}"
                ));
                std::fs::write(
                    dir.join(format!("dist/{page}.html")),
                    format!("<p>{id}</p>"),
                )
                .unwrap();
            }
            std::fs::write(dir.join("aoe-plugin.toml"), &manifest).unwrap();
            if granted {
                config.plugins.insert(
                    id.to_string(),
                    PluginConfig {
                        grant: Some(CapabilityGrant {
                            manifest_hash: PluginManifest::hash_bytes(manifest.as_bytes()),
                            capabilities: Vec::new(),
                            env_policy: None,
                            run_files: Default::default(),
                            takeover_policy: None,
                            adapter_digests: Default::default(),
                            granted_at: crate::time::Timestamp::now(),
                        }),
                        ..PluginConfig::default()
                    },
                );
            }
        }
        update_config(|c| *c = config).expect("save config");
        crate::plugin::reload_registry();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_device_bound_frame_loads_its_page_only_through_a_page_ticket() {
        use base64::Engine;
        use tower::ServiceExt;
        let _app_dir = AppDirEnvGuard::new();
        install_page_plugins(&[("acme.board", true)], &["board", "notes"]);

        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some("secret-token".to_string()),
            |state| {
                state.login_manager =
                    std::sync::Arc::new(crate::server::login::LoginManager::new(Some("pw")))
            },
        );
        let login = std::sync::Arc::clone(&state.login_manager);
        let binding = [7u8; 32];
        let session = login.create_session(&binding, "203.0.113.7", "t").await;
        let binding = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(binding);
        let app = crate::server::test_support::build_router_for_test(state);
        let send =
            |method: &str, path: &str, cookie: String, bound: bool| {
                let mut req = axum::http::Request::builder()
                    .method(method)
                    .uri(path)
                    .header("host", "127.0.0.1")
                    .header("cookie", cookie)
                    .header("sec-fetch-dest", "iframe");
                if bound {
                    req = req.header("x-aoe-device-binding", &binding);
                }
                let mut req = req.body(axum::body::Body::empty()).unwrap();
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    std::net::SocketAddr::from(([203, 0, 113, 7], 5555)),
                ));
                app.clone().oneshot(req)
            };
        let board = "/api/plugins/acme.board/pages/board";
        let base = format!("aoe_token=secret-token; aoe_session={session}");

        let resp = send("GET", board, base.clone(), false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "no ticket");
        let resp = send("POST", &format!("{board}/ticket"), base.clone(), false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "unbound mint");
        let resp = send(
            "POST",
            "/api/plugins/acme.board/pages/absent/ticket",
            base.clone(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "undeclared page");

        let resp = send("POST", &format!("{board}/ticket"), base.clone(), true)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let set_cookie = resp
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .find(|c| c.starts_with("aoe_page_ticket="))
            .expect("ticket cookie");
        for attr in [
            "HttpOnly",
            "SameSite=Strict",
            &format!("Path={board};"),
            "Max-Age=60",
        ] {
            assert!(set_cookie.contains(attr), "{set_cookie} lacks {attr}");
        }
        let ticket = set_cookie.split(';').next().unwrap().to_string();
        let with_ticket = format!("{base}; {ticket}");

        let resp = send("GET", board, with_ticket.clone(), false)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "ticketed frame load");
        for path in [
            "/api/plugins/acme.board/pages/notes",
            "/api/plugins/ui-state",
        ] {
            let resp = send("GET", path, with_ticket.clone(), false).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
        }

        login.invalidate_session(&session).await;
        let resp = send("GET", board, with_ticket, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "after logout");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_frame_without_the_token_cookie_loads_its_page_once_through_a_ticket() {
        use crate::server::test_support::{
            build_router_for_test, build_test_app_state_with_policy,
        };
        use tower::ServiceExt;
        let _app_dir = AppDirEnvGuard::new();
        install_page_plugins(&[("acme.board", true)], &["board", "notes"]);
        let token = Some("secret-token".to_string());
        let app = build_router_for_test(build_test_app_state_with_policy(
            vec![],
            vec![],
            vec![],
            token,
        ));
        let send = async |method: &str, path: &str, auth: &str| {
            let req = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1")
                .header("authorization", auth)
                .body(axum::body::Body::empty())
                .unwrap();
            let (head, body) = app.clone().oneshot(req).await.unwrap().into_parts();
            let body = axum::body::to_bytes(body, 64 * 1024).await.unwrap();
            (head, String::from_utf8(body.to_vec()).unwrap())
        };
        let board = "/api/plugins/acme.board/pages/board";
        let with_ticket = async |path: &str| {
            let (_, body) = send("POST", &format!("{board}/ticket"), "Bearer secret-token").await;
            let minted: serde_json::Value = serde_json::from_str(&body).expect("a ticket");
            format!("{path}?ticket={}", minted["ticket"].as_str().unwrap())
        };
        let framed = with_ticket(board).await;
        let (head, body) = send("GET", &framed, "").await;
        assert_eq!(head.status, StatusCode::OK, "{body}");
        for leak in ["set-cookie", "x-aoe-token"] {
            assert!(!head.headers.contains_key(leak), "{leak}");
        }
        let (head, body) = send("GET", &framed, "").await;
        assert_eq!(head.status, StatusCode::UNAUTHORIZED, "second use");
        assert_eq!(head.headers["x-frame-options"], "SAMEORIGIN");
        assert!(body.contains("signInFailed"), "{body}");
        for other in ["acme.board/pages/notes", "ui-state"] {
            let path = &format!("/api/plugins/{other}");
            let (head, _) = send("GET", &with_ticket(path).await, "").await;
            assert_eq!(head.status, StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_and_config_revisions_change_without_new_entries() {
        use axum::http::HeaderMap;
        let _app_dir = AppDirEnvGuard::new();
        let manifest =
            "id = \"acme.quiet\"\nname = \"Quiet\"\nversion = \"1.0.0\"\napi_version = 16\n";
        let dir = crate::plugin::plugins_dir().unwrap().join("acme.quiet");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        update_config(|c| {
            c.plugins.insert(
                "acme.quiet".to_string(),
                PluginConfig {
                    grant: Some(CapabilityGrant {
                        manifest_hash: PluginManifest::hash_bytes(manifest.as_bytes()),
                        capabilities: Vec::new(),
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..PluginConfig::default()
                },
            );
        })
        .expect("save config");
        crate::plugin::reload_registry();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let snapshot = || {
            let state = state.clone();
            async move {
                let resp = plugin_ui_state(State(state), None, HeaderMap::new()).await;
                let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            }
        };

        let before = snapshot().await;
        plugin::install::set_enabled("acme.quiet", false).expect("disable plugin");
        let disabled = snapshot().await;
        plugin::install::set_enabled("acme.quiet", true).expect("enable plugin");
        let enabled = snapshot().await;
        update_config(|c| {
            c.session
                .custom_agents
                .insert("quiet-bot".into(), "/opt/custom/quiet --serve".into());
        })
        .expect("save config");
        let configured = snapshot().await;

        for state in [&before, &disabled, &enabled, &configured] {
            assert_eq!(state["entries"], json!([]));
        }
        let registry_revision =
            |state: &serde_json::Value| state["registry_revision"].as_u64().expect("revision");
        assert!(registry_revision(&disabled) > registry_revision(&before));
        assert!(registry_revision(&enabled) > registry_revision(&disabled));
        let config_revision =
            |state: &serde_json::Value| state["config_revision"].as_u64().expect("revision");
        assert!(config_revision(&configured) > config_revision(&enabled));
        crate::session::config::update_app_state(|state| state.home_list_width = Some(240))
            .expect("save state");
        let state_saved = snapshot().await;
        assert_eq!(config_revision(&state_saved), config_revision(&configured));
    }

    fn cli_plugin(id: &str, command: &str, cli: &str) -> plugin::registry::LoadedPlugin {
        let manifest = format!(
            "id = \"{id}\"\nname = \"CLI test\"\nversion = \"1.0.0\"\napi_version = 75\n\
             [[commands]]\nid = \"{command}\"\n{cli}"
        );
        plugin::registry::LoadedPlugin {
            manifest: PluginManifest::from_toml_str(&manifest).unwrap(),
            manifest_hash: PluginManifest::hash_bytes(manifest.as_bytes()),
            enabled: true,
            granted: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: plugin::registry::ValidationState::Local,
            source: None,
            dir: None,
        }
    }

    fn cli_state(read_only: bool, cityhall: bool) -> std::sync::Arc<AppState> {
        let mut session = crate::session::Instance::new("CLI", "/tmp");
        session.id = "test-session".into();
        crate::server::test_support::build_test_app_state_with_policy_configured(
            vec![session],
            Vec::new(),
            Vec::new(),
            Some("test-token".into()),
            |state| {
                state.read_only = read_only;
                state.cityhall_mode = cityhall;
                state.plugin_host = Some(
                    plugin::host::PluginHost::new(
                        &crate::session::get_app_dir().unwrap(),
                        "default",
                        None,
                        state.runtime.work.clone(),
                    )
                    .unwrap(),
                );
            },
        )
    }

    async fn command_route(
        app: axum::Router,
        token: &str,
        fqid: Option<&str>,
        body: serde_json::Value,
    ) -> Response {
        use tower::ServiceExt;
        let req = if let Some(fqid) = fqid {
            axum::http::Request::post(format!("/api/plugins/commands/{fqid}/invoke"))
        } else {
            axum::http::Request::get("/api/plugins/commands")
        };
        let mut req = req
            .header("host", "127.0.0.1")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                54321,
            ))));
        app.oneshot(req).await.unwrap()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cli_command_selects_structured_identity_even_when_the_fqid_collides() {
        let _dir = AppDirEnvGuard::new();
        let state = cli_state(false, false);
        let host = state.plugin_host.as_ref().unwrap();
        let mut plain = cli_plugin("acme.cli", "repo.status", "cli = \"daemon\"");
        plain.manifest.commands.push(
            cli_plugin("acme.cli", "legacy", "")
                .manifest
                .commands
                .remove(0),
        );
        let scoped = cli_plugin("acme.cli.repo", "status", "cli = \"session\"");
        let mut plain_stdin = host
            .register_test_inbound(plain.id(), &plain.manifest_hash)
            .await;
        let mut scoped_stdin = host
            .register_test_inbound(scoped.id(), &scoped.manifest_hash)
            .await;
        let _registry = plugin::install_test_registry(vec![plain, scoped]);
        let app = crate::server::test_support::build_router_for_test(state.clone());

        for (plugin_id, command_id, session, target) in [
            ("acme.cli", "repo.status", None, &mut plain_stdin),
            (
                "acme.cli.repo",
                "status",
                Some("test-session"),
                &mut scoped_stdin,
            ),
        ] {
            let argv = json!(["hello world", "", "é", "--flag"]);
            let mut payload =
                json!({"version":1,"plugin_id":plugin_id,"command_id":command_id,"argv":argv});
            let mut params = json!({"command_id":command_id,"argv":argv});
            if let Some(id) = session {
                payload["session_id"] = json!(id);
                params["session_id"] = json!(id);
            }
            let response = command_route(
                app.clone(),
                "test-token",
                Some("plugin.acme.cli.repo.status"),
                json!({"cli":payload}),
            );
            let worker = async {
                let frame = target.recv().await.unwrap().line();
                let call: serde_json::Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(call["method"], "plugin.command.run");
                assert_eq!(call["params"], params);
                assert!(
                    host.answer_test_request(
                        plugin_id,
                        &frame,
                        Ok(json!({"stdout":"yes","stderr":"note","exit_code":124}))
                    )
                    .await
                );
            };
            let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::join!(response, worker)
            })
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let response = command_route(
            app.clone(),
            "test-token",
            Some("plugin.acme.cli.legacy"),
            json!({"session_id":"test-session"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let call: serde_json::Value =
            serde_json::from_str(&plain_stdin.try_recv().unwrap().line()).unwrap();
        assert_eq!(
            call,
            json!({"jsonrpc":"2.0","method":"plugin.command.invoke","params":{"command":"plugin.acme.cli.legacy","session_id":"test-session"}})
        );
        assert!(scoped_stdin.try_recv().is_err());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cli_command_refusals_do_not_queue_worker_frames() {
        use crate::daemon::ApiErrorCode as Code;
        let _dir = AppDirEnvGuard::new();
        let plain = cli_plugin("acme.cli", "status", "cli = \"daemon\"");
        let scoped = cli_plugin("acme.scoped", "status", "cli = \"session\"");
        let mut disabled = cli_plugin("acme.disabled", "status", "cli = \"daemon\"");
        disabled.enabled = false;
        let state = cli_state(false, false);
        let host = state.plugin_host.as_ref().unwrap();
        let mut plain_rx = host
            .register_test_inbound(plain.id(), &plain.manifest_hash)
            .await;
        let mut scoped_rx = host
            .register_test_inbound(scoped.id(), &scoped.manifest_hash)
            .await;
        let mut disabled_rx = host
            .register_test_inbound(disabled.id(), &disabled.manifest_hash)
            .await;
        let _registry = plugin::install_test_registry(vec![plain, scoped, disabled]);
        let route = crate::server::test_support::build_router_for_test;
        let app = route(state.clone());
        let payload = |plugin: &str| json!({"cli":{"version":1,"plugin_id":plugin,"command_id":"status","argv":[]}});
        let mut with_session = payload("acme.cli");
        with_session["cli"]["session_id"] = json!("test-session");
        let mut missing_session = payload("acme.scoped");
        missing_session["cli"]["session_id"] = json!("missing-session");
        let mut too_many = payload("acme.cli");
        too_many["cli"]["argv"] = json!(vec![""; 129]);
        let mut oversized = payload("acme.cli");
        oversized["cli"]["argv"] = json!(["é".repeat(8193)]);
        for (plugin, body, expected) in [
            ("acme.cli", with_session, Code::PluginCliContext),
            (
                "acme.scoped",
                payload("acme.scoped"),
                Code::PluginCliContext,
            ),
            ("acme.scoped", missing_session, Code::UnknownSession),
            ("acme.cli", payload("acme.scoped"), Code::UnknownCommand),
            (
                "acme.disabled",
                payload("acme.disabled"),
                Code::UnknownCommand,
            ),
            ("acme.cli", too_many, Code::PluginCliArguments),
            ("acme.cli", oversized, Code::PluginCliArguments),
        ] {
            let response = command_route(
                app.clone(),
                "test-token",
                Some(&format!("plugin.{plugin}.status")),
                body,
            )
            .await;
            assert_eq!(
                Code::from_headers(response.status(), response.headers(), false),
                Some(expected)
            );
        }
        let fqid = Some("plugin.acme.cli.status");
        let denied = command_route(app.clone(), "wrong", fqid, payload("acme.cli")).await;
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let read_only = route(cli_state(true, false));
        let catalog = command_route(read_only.clone(), "test-token", None, json!(null)).await;
        assert_eq!(catalog.status(), StatusCode::OK);
        let cityhall = route(cli_state(false, true));
        let blocked_catalog =
            command_route(cityhall.clone(), "test-token", None, json!(null)).await;
        assert_eq!(
            Code::from_headers(blocked_catalog.status(), blocked_catalog.headers(), false),
            Some(Code::CityhallMode)
        );
        for (app, expected) in [(read_only, Code::ReadOnly), (cityhall, Code::CityhallMode)] {
            let response = command_route(app, "test-token", fqid, payload("acme.cli")).await;
            assert_eq!(
                Code::from_headers(response.status(), response.headers(), false),
                Some(expected)
            );
        }

        let mut mixed = payload("acme.cli");
        mixed["session_id"] = json!("test-session");
        let response = command_route(app, "test-token", fqid, mixed).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(plain_rx.try_recv().is_err());
        assert!(scoped_rx.try_recv().is_err());
        assert!(disabled_rx.try_recv().is_err());
    }

    fn install_lazy_plugin(id: &str) {
        let manifest = format!(
            "id = \"{id}\"\nname = \"Lazy\"\nversion = \"1.0.0\"\napi_version = 29\ncapabilities = [\"browser_open\"]\n\n\
             [[ui]]\nslot = \"pane\"\nid = \"lazy\"\nlazy = true\n\n[[ui]]\nslot = \"pane\"\nid = \"eager\"\n"
        );
        let dir = crate::plugin::plugins_dir().unwrap().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), &manifest).unwrap();
        update_config(|c| {
            c.plugins.insert(
                id.to_string(),
                PluginConfig {
                    grant: Some(CapabilityGrant {
                        manifest_hash: PluginManifest::hash_bytes(manifest.as_bytes()),
                        capabilities: vec!["browser_open".into()],
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..PluginConfig::default()
                },
            );
        })
        .expect("save config");
        crate::plugin::reload_registry();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_lazy_pane_is_rendered_by_the_worker_and_each_failure_has_its_own_status() {
        use crate::plugin::worker_requests::WorkerRequestError as E;
        use tower::ServiceExt;
        let _app_dir = AppDirEnvGuard::new();
        let id = "acme.lazy";
        install_lazy_plugin(id);
        let manifest_hash = plugin::registry().get(id).unwrap().manifest_hash.clone();

        let inst = crate::session::Instance::new("alpha", "/tmp/alpha");
        let session_id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            vec![inst],
            Vec::new(),
            Vec::new(),
            Some("secret-token".to_string()),
            |state| {
                state.plugin_host = Some(
                    plugin::host::PluginHost::new(
                        &crate::session::get_app_dir().unwrap(),
                        "default",
                        None,
                        state.runtime.work.clone(),
                    )
                    .unwrap(),
                );
            },
        );
        let host = state.plugin_host.clone().unwrap();
        let mut worker_stdin = host.register_test_inbound(id, &manifest_hash).await;
        let app = crate::server::test_support::build_router_for_test(state);
        let path = format!("/api/plugins/{id}/panes/lazy?session_id={session_id}");
        let rendered = json!({ "blocks": [{ "kind": "heading", "text": "PR Watch" }] });

        for (outcome, status, expected) in [
            (Ok(rendered.clone()), StatusCode::OK, rendered.clone()),
            (
                Err(E::NoWorker),
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": "no_worker" }),
            ),
            (
                Err(E::Timeout),
                StatusCode::GATEWAY_TIMEOUT,
                json!({ "error": "pane_timeout" }),
            ),
            (
                Err(E::Rejected),
                StatusCode::BAD_GATEWAY,
                json!({ "error": "pane_failed" }),
            ),
            (
                Ok(json!({ "bogus": 1 })),
                StatusCode::BAD_GATEWAY,
                json!({ "error": "invalid_pane" }),
            ),
        ] {
            let mut req = axum::http::Request::get(&path)
                .header("host", "127.0.0.1")
                .header("cookie", "aoe_token=secret-token")
                .body(axum::body::Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [203, 0, 113, 7],
                    5555,
                ))));
            let (stdin, host, session_id) = (&mut worker_stdin, &host, &session_id);
            let worker = async move {
                let frame = tokio::time::timeout(std::time::Duration::from_secs(10), stdin.recv())
                    .await
                    .expect("the worker is asked to render")
                    .expect("the host keeps the channel open")
                    .line();
                let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(request["method"], "ui.pane.render");
                assert_eq!(
                    request["params"],
                    json!({ "id": "lazy", "session_id": session_id })
                );
                assert!(host.answer_test_request(id, &frame, outcome).await);
            };
            let (resp, ()) = tokio::join!(app.clone().oneshot(req), worker);
            let resp = resp.unwrap();
            assert_eq!(resp.status(), status);
            let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if status == StatusCode::OK {
                assert_eq!(body, expected);
            } else {
                assert_eq!(body["error"], expected["error"], "{body}");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_lazy_pane_is_marked_in_the_snapshot_and_served_only_for_known_panes() {
        use tower::ServiceExt;
        let _app_dir = AppDirEnvGuard::new();
        let id = "acme.lazy";
        install_lazy_plugin(id);

        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some("secret-token".to_string()),
            |state| {
                state.plugin_host = Some(
                    plugin::host::PluginHost::new(
                        &crate::session::get_app_dir().unwrap(),
                        "default",
                        None,
                        state.runtime.work.clone(),
                    )
                    .unwrap(),
                );
            },
        );
        let host = state.plugin_host.clone().unwrap();
        host.set_test_ui_entries(
            id,
            "s1",
            &[
                (UiSlot::Pane, "lazy", json!({ "title": "stub" })),
                (UiSlot::Pane, "eager", json!({ "title": "eager" })),
                (UiSlot::RowBadge, "lazy", json!({ "text": "badge" })),
            ],
        );
        let app = crate::server::test_support::build_router_for_test(state);
        let get =
            |path: &str| {
                let mut req = axum::http::Request::get(path)
                    .header("host", "127.0.0.1")
                    .header("cookie", "aoe_token=secret-token")
                    .body(axum::body::Body::empty())
                    .unwrap();
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    std::net::SocketAddr::from(([203, 0, 113, 7], 5555)),
                ));
                app.clone().oneshot(req)
            };
        let snapshot = get("/api/plugins/ui-state").await.unwrap();
        assert_eq!(snapshot.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(snapshot.into_body(), 65536)
            .await
            .unwrap();
        let snapshot: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let marked: std::collections::BTreeMap<_, _> = snapshot["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    format!(
                        "{}/{}",
                        e["slot"].as_str().unwrap(),
                        e["id"].as_str().unwrap()
                    ),
                    e["lazy"].as_bool().unwrap_or(false),
                )
            })
            .collect();
        assert_eq!(
            marked,
            [
                ("pane/eager".to_string(), false),
                ("pane/lazy".to_string(), true),
                ("row-badge/lazy".to_string(), false),
            ]
            .into()
        );
        assert!(snapshot["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["plugin_name"] == "Lazy" && entry["links_openable"] == true));

        for (path, code) in [
            (
                "/api/plugins/acme.lazy/panes/eager?session_id=s1",
                "unknown_pane",
            ),
            (
                "/api/plugins/acme.lazy/panes/nope?session_id=s1",
                "unknown_pane",
            ),
            (
                "/api/plugins/acme.none/panes/lazy?session_id=s1",
                "unknown_pane",
            ),
            (
                "/api/plugins/acme.lazy/panes/lazy?session_id=s1",
                "unknown_session",
            ),
        ] {
            let resp = get(path).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["error"], code, "{path}: {json}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ui_state_validator_changes_with_the_snapshot() {
        use axum::http::{header, HeaderMap};
        let _app_dir = AppDirEnvGuard::new();
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.plugin_host = Some(
                    plugin::host::PluginHost::new(
                        &crate::session::get_app_dir().unwrap(),
                        "default",
                        None,
                        state.runtime.work.clone(),
                    )
                    .unwrap(),
                );
            });

        let first = plugin_ui_state(State(state.clone()), None, HeaderMap::new()).await;
        let etag = first.headers()[header::ETAG].clone();

        state.plugin_host.as_ref().unwrap().notify_host(
            "acme.worker",
            plugin::ui_state::Tone::Info,
            "changed".into(),
            None,
        );

        let mut revalidate = HeaderMap::new();
        revalidate.insert(header::IF_NONE_MATCH, etag.clone());
        let after = plugin_ui_state(State(state), None, revalidate).await;
        assert_eq!(
            after.status(),
            StatusCode::OK,
            "a changed snapshot is resent"
        );
        assert_ne!(after.headers()[header::ETAG], etag);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_page_opened_again_is_resent_only_when_its_file_or_policy_changed() {
        use axum::http::{header, HeaderMap};
        let _app_dir = AppDirEnvGuard::new();
        install_page_plugins(&[("acme.board", true)], &["board"]);
        let get = async |query: &str, headers: &HeaderMap| {
            let uri = format!("/api/plugins/acme.board/pages/board{query}");
            let ids = ("acme.board".to_string(), "board".to_string());
            let resp = serve_plugin_page(Path(ids), uri.parse().unwrap(), headers.clone()).await;
            let (parts, body) = resp.into_parts();
            let body = axum::body::to_bytes(body, 1024).await.unwrap();
            (parts.status, parts.headers, body)
        };

        let (status, first, _) = get("", &HeaderMap::new()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first[header::CACHE_CONTROL], "private, no-cache");
        let mut again = HeaderMap::new();
        again.insert(header::IF_NONE_MATCH, first[header::ETAG].clone());
        let (status, unchanged, body) = get("", &again).await;
        assert_eq!((status, body.len()), (StatusCode::NOT_MODIFIED, 0));
        assert_eq!(unchanged, first, "a browser stores the headers of a 304");

        let page = b"<p>acme.board</p>".to_vec();
        for (csp, status) in [
            (PLUGIN_PAGE_CSP, StatusCode::NOT_MODIFIED),
            ("sandbox", StatusCode::OK),
        ] {
            assert_eq!(
                revalidated_page_response(page.clone(), csp, &again).status(),
                status,
                "{csp}"
            );
        }
        let dir = crate::plugin::plugins_dir().unwrap().join("acme.board");
        std::fs::write(dir.join("dist/board.html"), "<p>new</p>").unwrap();
        assert_eq!(&get("", &again).await.2[..], b"<p>new</p>");

        let (_, ticketed, _) = get("?ticket=spent", &again).await;
        assert_eq!(ticketed[header::CACHE_CONTROL], "private, no-store");
    }

    /// Asks the real router for `path`, as a signed-in browser or without any sign-in.
    async fn ask(
        app: &axum::Router,
        signed_in: bool,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:8080");
        if signed_in {
            req = req.header("cookie", "aoe_token=secret-token");
        }
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let peer = std::net::SocketAddr::from(([203, 0, 113, 7], 5555));
        let req = req
            .extension(axum::extract::ConnectInfo(peer))
            .body(axum::body::Body::empty())
            .unwrap();
        let (parts, body) = app.clone().oneshot(req).await.unwrap().into_parts();
        let body = axum::body::to_bytes(body, 64 * 1024).await.unwrap();
        let body = String::from_utf8_lossy(&body).into_owned();
        (parts.status, parts.headers, body)
    }

    const FOLDER_PAGE: &str = "/api/plugins/acme.board/pages/board";

    /// A page with a folder of files, and a router that needs the sign-in of [`ask`].
    fn page_with_folder() -> (axum::Router, PathBuf) {
        install_pages(
            &[("acme.board", true), ("acme.other", true)],
            &["board"],
            63,
            "files = \"dist/board\"\n",
        );
        for id in ["acme.board", "acme.other"] {
            let dist = plugin::plugins_dir().unwrap().join(id).join("dist");
            std::fs::create_dir(dist.join("board")).unwrap();
            std::fs::write(dist.join("board/a.js"), "let a").unwrap();
            let html = "<script src=/plugin-page-files/a.js></script>";
            std::fs::write(dist.join("board.html"), html).unwrap();
        }
        plugin::reload_registry();
        let state = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some("secret-token".to_string()),
        );
        let dist = plugin::plugins_dir().unwrap().join("acme.board/dist");
        (
            crate::server::test_support::build_router_for_test(state),
            dist,
        )
    }

    fn file_address(html: &str) -> String {
        let (_, rest) = html.split_once("src=").expect(html);
        rest.split_once('>').unwrap().0.to_string()
    }

    const FROM_PAGE: &[(&str, &str)] = &[
        ("origin", "null"),
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-dest", "script"),
    ];

    #[tokio::test]
    #[serial_test::serial]
    async fn a_page_file_needs_only_its_key_which_is_never_logged() {
        let _app_dir = AppDirEnvGuard::new();
        let (app, _) = page_with_folder();
        let (_logs, log) = crate::server::test_helpers::capture_logs();
        let (_, headers, html) = ask(&app, true, "GET", FOLDER_PAGE, &[]).await;
        let file = file_address(&html);
        let folder = file.strip_suffix("a.js").unwrap();
        let csp = headers["content-security-policy"].to_str().unwrap();
        for source in ["script-src 'unsafe-inline'", "img-src", "font-src"] {
            let allowed = format!("{source} 127.0.0.1:8080{folder}");
            assert!(csp.contains(&allowed), "{csp}");
        }

        let (status, headers, body) = ask(&app, false, "GET", &file, FROM_PAGE).await;
        assert_eq!((status, &body[..]), (StatusCode::OK, "let a"));
        assert_eq!(headers["access-control-allow-origin"], "*");

        let key = folder.trim_end_matches('/').rsplit_once('/').unwrap().1;
        let dashboard = &[("sec-fetch-site", "same-origin")];
        let opened = &[("sec-fetch-dest", "document")];
        let website = &[("origin", "https://example.org")];
        for (method, path, headers) in [
            ("GET", format!("{folder}b.js"), FROM_PAGE),
            ("GET", format!("{folder}../board.html"), FROM_PAGE),
            ("GET", format!("{folder}%2e%2e/board.html"), FROM_PAGE),
            ("GET", file.replace("acme.board", "acme.other"), FROM_PAGE),
            ("GET", file.replace("acme.board", "acme.none"), FROM_PAGE),
            ("GET", file.replace(key, &"0".repeat(64)), FROM_PAGE),
            ("GET", format!("{file}?x=1"), FROM_PAGE),
            ("GET", file.clone(), dashboard),
            ("GET", file.clone(), opened),
            ("GET", file.clone(), website),
            ("POST", file.clone(), FROM_PAGE),
        ] {
            let (status, _, body) = ask(&app, false, method, &path, headers).await;
            assert!(status.is_client_error(), "{method} {path}: {status}");
            assert!(!body.contains(key), "{method} {path}: {body}");
        }
        let log = String::from_utf8(log.lock().unwrap().clone()).unwrap();
        assert!(
            log.contains("/api/plugins/{id}/files/{key}/{*path}"),
            "{log}"
        );
        assert!(!log.contains(key), "{log}");

        update_config(|c| c.plugins.get_mut("acme.board").unwrap().enabled = false).unwrap();
        plugin::reload_registry();
        let (status, ..) = ask(&app, false, "GET", &file, FROM_PAGE).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "a disabled plugin");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_stored_page_gives_its_key_only_to_a_sign_in_and_while_it_works() {
        let _app_dir = AppDirEnvGuard::new();
        let (app, dist) = page_with_folder();
        let (_, headers, html) = ask(&app, true, "GET", FOLDER_PAGE, &[]).await;
        let tag = headers["etag"].to_str().unwrap().to_string();
        let again: &[(&str, &str)] = &[("if-none-match", &tag)];
        let (status, ..) = ask(&app, true, "GET", FOLDER_PAGE, again).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);

        let (status, headers, body) = ask(&app, false, "GET", FOLDER_PAGE, again).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(headers.get("etag").is_none() && !body.contains("/files/"));

        std::fs::write(dist.join("board/a.js"), "let b").unwrap();
        plugin::reload_registry();
        let (status, _, updated) = ask(&app, true, "GET", FOLDER_PAGE, again).await;
        assert_eq!(status, StatusCode::OK, "only the folder changed");
        let (old, new) = (file_address(&html), file_address(&updated));
        assert_eq!(ask(&app, false, "GET", &new, FROM_PAGE).await.2, "let b");
        let (status, ..) = ask(&app, false, "GET", &old, FROM_PAGE).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "the old key");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_featured_page_gets_web_images_only_when_it_asks_and_while_unchanged() {
        use tower::ServiceExt;
        let _app_dir = AppDirEnvGuard::new();
        let pins = tempfile::tempdir().unwrap();
        let index = pins.path().join("featured.toml");
        let _featured =
            crate::session::test_support::EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
        let dir = crate::plugin::plugins_dir().unwrap().join("acme.board");
        let pinned = |keys: &str| {
            install_pages(&[("acme.board", true)], &["board"], 64, keys);
            let hash = crate::plugin::integrity::tree_hash(&dir).unwrap();
            let pin = format!("[plugins.\"acme.board\"]\nsource = \"gh:acme/board\"\nversions = {{ \"1.0.0\" = \"{hash}\" }}\n");
            std::fs::write(&index, pin).unwrap();
            crate::plugin::reload_registry();
        };
        let state = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some("secret-token".to_string()),
        );
        let app = crate::server::test_support::build_router_for_test(state);
        let web_images =
            async || {
                let mut req = axum::http::Request::get("/api/plugins/acme.board/pages/board")
                    .header("host", "127.0.0.1")
                    .header("cookie", "aoe_token=secret-token")
                    .body(axum::body::Body::empty())
                    .unwrap();
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    std::net::SocketAddr::from(([203, 0, 113, 7], 5555)),
                ));
                let resp = app.clone().oneshot(req).await.unwrap();
                resp.headers()["content-security-policy"]
                    .to_str()
                    .unwrap()
                    .contains("img-src https: ")
            };
        pinned("");
        assert!(!web_images().await, "a pinned release that does not ask");
        pinned("web_images = true\nfiles = \"dist\"\n");
        assert!(web_images().await);
        std::fs::write(
            dir.join("dist/board.html"),
            "<img src=\"https://x.example/a\">",
        )
        .unwrap();
        assert!(!web_images().await, "a page file changed in place");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_active_plugins_page_is_delivered_through_the_real_route() {
        use tower::ServiceExt;
        let _app_dir = AppDirEnvGuard::new();
        // `acme.idle` is installed but never granted, so it is inactive.
        install_page_plugins(&[("acme.board", true), ("acme.idle", false)], &["board"]);

        let state = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some("secret-token".to_string()),
        );
        let app = crate::server::test_support::build_router_for_test(state);
        let get =
            |path: &str| {
                let mut req = axum::http::Request::get(path)
                    .header("host", "127.0.0.1")
                    .header("cookie", "aoe_token=secret-token")
                    .header("sec-fetch-dest", "iframe")
                    .body(axum::body::Body::empty())
                    .unwrap();
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    std::net::SocketAddr::from(([203, 0, 113, 7], 5555)),
                ));
                app.clone().oneshot(req)
            };

        let resp = get("/api/plugins/acme.board/pages/board").await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let header = |name| {
            resp.headers()
                .get(name)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(header("content-security-policy"), PLUGIN_PAGE_CSP);
        assert_eq!(header("x-frame-options"), "SAMEORIGIN");
        assert_eq!(header("content-type"), "text/html; charset=utf-8");
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"<p>acme.board</p>");

        let resp = get("/api/plugins/acme.idle/pages/board").await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let pages = async || {
            let resp = get("/api/plugins/ui-state").await.unwrap();
            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["pages"].clone()
        };
        assert_eq!(
            pages().await,
            json!([{
                "plugin_id": "acme.board",
                "id": "board",
                "title": "Board",
                "icon": null,
                "url": "/api/plugins/acme.board/pages/board",
                "capabilities": [],
                "deep_link": false,
                "search": false,
                "placement": "header",
                "split_view": false,
                "web_images": false,
                "hidden": false,
                "revision": PluginManifest::hash_bytes(b"<p>acme.board</p>"),
            }])
        );

        // An update that changes the page's file gives it another revision.
        let entry = crate::plugin::plugins_dir()
            .unwrap()
            .join("acme.board/dist/board.html");
        std::fs::write(entry, "<p>new</p>").unwrap();
        crate::plugin::reload_registry();
        assert_eq!(
            pages().await[0]["revision"],
            PluginManifest::hash_bytes(b"<p>new</p>")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ui_state_hides_a_page_while_its_setting_is_off() {
        let _app_dir = AppDirEnvGuard::new();
        let id = "acme.desks";
        let mut manifest = format!(
            "id = \"{id}\"\nname = \"Desks\"\nversion = \"1.0.0\"\napi_version = {}\n\
             capabilities = [\"process.spawn\"]\n",
            aoe_plugin_api::API_VERSION
        );
        for (key, default) in [
            ("on", "default = true\n"),
            ("off", "default = false\n"),
            ("unset", ""),
        ] {
            manifest.push_str(&format!(
                "\n[[settings]]\nkey = \"{key}\"\ntype = \"bool\"\n{default}\n\
                 [[ui]]\nslot = \"page\"\nid = \"{key}\"\ntitle = \"Desk\"\nentry = \"desk.html\"\nvisible_when = \"{key}\"\n\
                 terminal = [\"bin/view\"]\n"
            ));
        }
        let dir = crate::plugin::plugins_dir().unwrap().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), &manifest).unwrap();
        update_config(|c| {
            c.plugins.insert(
                id.to_string(),
                PluginConfig {
                    grant: Some(CapabilityGrant {
                        manifest_hash: PluginManifest::hash_bytes(manifest.as_bytes()),
                        capabilities: vec!["process.spawn".into()],
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..PluginConfig::default()
                },
            );
        })
        .expect("save config");
        crate::plugin::reload_registry();

        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let body = |principal: Option<Principal>| {
            let state = State(state.clone());
            let principal = principal.map(axum::Extension);
            async move {
                let resp = plugin_ui_state(state, principal, axum::http::HeaderMap::new()).await;
                let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            }
        };
        let hidden = || async {
            let body = body(None).await;
            let pages = body["pages"].as_array().unwrap().clone();
            pages
                .iter()
                .map(|p| (p["id"].as_str().unwrap().to_string(), p["hidden"] == true))
                .collect::<Vec<_>>()
        };
        let want = |on, off, unset| {
            vec![
                ("on".to_string(), on),
                ("off".to_string(), off),
                ("unset".to_string(), unset),
            ]
        };
        assert_eq!(hidden().await, want(false, true, true), "defaults");

        // No registry reload: the next poll reads the new values.
        update_config(|c| {
            let settings = &mut c.plugins.get_mut(id).unwrap().settings;
            settings.insert("on".into(), false.into());
            settings.insert("off".into(), true.into());
            settings.insert("unset".into(), true.into());
        })
        .expect("save config");
        assert_eq!(hidden().await, want(true, false, false), "changed");

        // The terminal app's rows go to the local owner only.
        for (principal, rows) in [
            (Principal::TokenHolder, 0),
            (Principal::LocalPeer { uid: 1000 }, 2),
        ] {
            let body = body(Some(principal)).await;
            let listed = body["terminal_pages"].as_array().unwrap().len();
            assert_eq!(listed, rows, "{principal:?}");
        }
    }

    /// The relative tag is inlined on the real route. The opaque document never fetches it.
    #[cfg(feature = "web")]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_served_plugin_page_inlines_its_bridge_script_tag() {
        use tower::ServiceExt;
        let _app_dir = AppDirEnvGuard::new();
        install_page_plugins(&[("acme.board", true)], &["board"]);
        std::fs::write(
            crate::plugin::plugins_dir()
                .unwrap()
                .join("acme.board/dist/board.html"),
            "<script src=\"/plugin-page-bridge.js\"></script><script src=/plugin-page-bridge.js></script>",
        )
        .unwrap();

        let state = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some("secret-token".to_string()),
        );
        let app = crate::server::test_support::build_router_for_test(state);
        let mut req = axum::http::Request::get("/api/plugins/acme.board/pages/board")
            .header("host", "127.0.0.1")
            .header("cookie", "aoe_token=secret-token")
            .header("sec-fetch-dest", "iframe")
            .body(axum::body::Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [203, 0, 113, 7],
                5555,
            ))));
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-security-policy")
                .unwrap()
                .to_str()
                .unwrap(),
            PLUGIN_PAGE_CSP
        );
        let body = axum::body::to_bytes(resp.into_body(), 256 * 1024)
            .await
            .unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("aoePageBridge"), "{text:.160}");
        assert!(
            !text.contains("src=\"/plugin-page-bridge.js\""),
            "{text:.160}"
        );
        assert!(!text.contains("src=/plugin-page-bridge.js"), "{text:.160}");
    }

    /// Under passphrase-only auth an `<img>` load of an installed icon needs a live session
    /// but not its device binding.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_installed_icon_loads_on_an_unbound_session_under_passphrase_auth() {
        use tower::ServiceExt;
        let _app_dir = AppDirEnvGuard::new();
        let dir = crate::plugin::plugins_dir().unwrap().join("acme.logo");
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(
            dir.join("aoe-plugin.toml"),
            "id = \"acme.logo\"\nname = \"Logo\"\nversion = \"1.0.0\"\napi_version = 16\nicon_asset = \"assets/icon.png\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("assets/icon.png"), b"png-bytes").unwrap();
        crate::plugin::reload_registry();

        let login = std::sync::Arc::new(crate::server::login::LoginManager::new(Some("pw")));
        let session = login.create_session(&[7u8; 32], "203.0.113.7", "t").await;
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            |state| state.login_manager = std::sync::Arc::clone(&login),
        );
        let app = crate::server::test_support::build_router_for_test(state);
        let get =
            |cookie: Option<String>| {
                let mut req =
                    axum::http::Request::get("/plugin-icons/acme.logo").header("host", "127.0.0.1");
                if let Some(cookie) = cookie {
                    req = req.header("cookie", cookie);
                }
                let mut req = req.body(axum::body::Body::empty()).unwrap();
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    std::net::SocketAddr::from(([203, 0, 113, 7], 5555)),
                ));
                app.clone().oneshot(req)
            };
        let cookie = format!("aoe_session={session}");

        let resp = get(None).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "no session");

        let resp = get(Some(cookie.clone())).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "image/png");
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"png-bytes");

        login.invalidate_session(&session).await;
        let resp = get(Some(cookie)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "after logout");
    }

    #[test]
    #[serial_test::serial]
    fn composer_snapshot_forwarding_requires_active_composer_read_capability() {
        let _app_dir = AppDirEnvGuard::new();

        let reader_id = "dev.example.reader";
        let plain_id = "dev.example.plain";
        let reader_caps = ["runtime.worker", CAP_COMPOSER_READ];
        let plain_caps = ["runtime.worker"];
        let reader_hash = write_plugin_manifest("reader", reader_id, &reader_caps);
        let plain_hash = write_plugin_manifest("plain", plain_id, &plain_caps);

        let mut config = Config::default();
        config.plugins.insert(
            reader_id.to_string(),
            PluginConfig {
                grant: Some(CapabilityGrant {
                    manifest_hash: reader_hash,
                    capabilities: reader_caps.iter().map(|cap| cap.to_string()).collect(),
                    env_policy: None,
                    run_files: Default::default(),
                    takeover_policy: None,
                    adapter_digests: Default::default(),
                    granted_at: crate::time::Timestamp::now(),
                }),
                ..PluginConfig::default()
            },
        );
        config.plugins.insert(
            plain_id.to_string(),
            PluginConfig {
                grant: Some(CapabilityGrant {
                    manifest_hash: plain_hash,
                    capabilities: plain_caps.iter().map(|cap| cap.to_string()).collect(),
                    env_policy: None,
                    run_files: Default::default(),
                    takeover_policy: None,
                    adapter_digests: Default::default(),
                    granted_at: crate::time::Timestamp::now(),
                }),
                ..PluginConfig::default()
            },
        );
        update_config(|c| *c = config).expect("save config");
        crate::plugin::reload_registry();

        let mut reader_params = json!({
            "composer": {"text": "secret draft", "selection_start": 0, "selection_end": 6},
            "other": true,
        });
        strip_composer_snapshot_without_capability(reader_id, &mut reader_params);
        assert!(reader_params.get("composer").is_some());

        let mut plain_params = json!({
            "composer": {"text": "secret draft", "selection_start": 0, "selection_end": 6},
            "other": true,
        });
        strip_composer_snapshot_without_capability(plain_id, &mut plain_params);
        assert!(plain_params.get("composer").is_none());
        assert_eq!(plain_params.get("other"), Some(&json!(true)));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_sessions_serve_host_profile_worker_rows_only_with_session_read() {
        use tower::ServiceExt;
        let _app_dir = AppDirEnvGuard::new();
        let reader_caps = ["runtime.worker", CAP_SESSION_READ];
        let plain_caps = ["runtime.worker"];
        let mut config = Config::default();
        for (dir, id, caps) in [
            ("reader", "dev.example.reader", &reader_caps[..]),
            ("plain", "dev.example.plain", &plain_caps[..]),
        ] {
            let hash = write_plugin_manifest(dir, id, caps);
            config.plugins.insert(
                id.to_string(),
                PluginConfig {
                    grant: Some(CapabilityGrant {
                        manifest_hash: hash,
                        capabilities: caps.iter().map(|cap| cap.to_string()).collect(),
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..PluginConfig::default()
                },
            );
        }
        update_config(|c| *c = config).expect("save config");
        crate::plugin::reload_registry();

        let mut inst = crate::session::Instance::new("alpha", "/tmp/alpha");
        inst.source_profile = "test".into();
        let expected = json!([crate::plugin::host_api::session_summary(&inst)]);
        let mut other = crate::session::Instance::new("beta", "/tmp/beta");
        other.source_profile = "other".into();
        let state = crate::server::test_support::build_test_app_state(vec![inst, other]);
        let app = crate::server::test_support::build_router_for_test(state);
        let get =
            |path: &str| {
                let mut req = axum::http::Request::get(path)
                    .header("host", "127.0.0.1")
                    .body(axum::body::Body::empty())
                    .unwrap();
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    std::net::SocketAddr::from(([127, 0, 0, 1], 5555)),
                ));
                app.clone().oneshot(req)
            };

        let resp = get("/api/plugins/dev.example.reader/sessions")
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["sessions"], expected);

        for id in ["dev.example.plain", "dev.example.absent"] {
            let resp = get(&format!("/api/plugins/{id}/sessions")).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{id}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_reads_answer_while_an_operation_runs() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let _operation = plugin::install::begin_operation().unwrap();
        let reads = async {
            let list = list_plugins(State(state.clone())).await;
            let job = plugin_job_status(
                State(state.clone()),
                Path("absent".into()),
                Query(JobLogQuery { tail: None }),
            )
            .await;
            (list.status(), job.status())
        };
        let statuses = tokio::time::timeout(std::time::Duration::from_secs(5), reads)
            .await
            .unwrap();
        assert_eq!(statuses, (StatusCode::OK, StatusCode::NOT_FOUND));
    }
}
