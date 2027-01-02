//! The files a plugin page loads beside its HTML, see `plugin::page_folder`.

use axum::extract::Path;
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

use crate::plugin;

/// What a page writes for its folder; the Daemon puts the address with the key in its place.
pub(super) const PAGE_FILES_PREFIX: &str = "/plugin-page-files/";

pub(crate) const PAGE_FILE_ROUTE: &str = "/api/plugins/{id}/files/{key}/{*path}";

/// Whether a path is, or tries to be, one of [`PAGE_FILE_ROUTE`]. It may hold a key, so it must not be logged.
pub(crate) fn is_page_file_path(path: &str) -> bool {
    path.strip_prefix("/api/plugins/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(_, rest)| rest.starts_with("files/"))
}

pub(super) fn page_files_address(plugin_id: &str, key: &str) -> String {
    format!("/api/plugins/{plugin_id}/files/{key}/")
}

/// The address as a policy source. A policy can name neither a path without its host nor an IPv6 literal.
pub(super) fn page_files_source(headers: &HeaderMap, uri: &Uri, address: &str) -> Option<String> {
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .or_else(|| uri.authority().map(|authority| authority.as_str()))?;
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
        .then(|| format!("{host}{address}"))
}

/// `GET /api/plugins/{id}/files/{key}/{path}`: no sign-in, the key stands in for it. Every refusal is the same 404.
pub async fn serve_plugin_page_file(
    Path((id, key, path)): Path<(String, String, String)>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let sent = |name: &str, allowed: &[&str]| {
        headers
            .get(name)
            .is_none_or(|value| allowed.iter().any(|a| value.as_bytes() == a.as_bytes()))
    };
    // The dashboard's policy trusts its own address, so a plugin's file must never run there. Browsers leave these
    // headers out over plain HTTP.
    if uri.query().is_some()
        || !sent("sec-fetch-site", &["cross-site"])
        || !sent("sec-fetch-dest", &["script", "style", "image", "font"])
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let found = tokio::task::spawn_blocking(move || {
        let registry = plugin::registry();
        let _tree = registry.hold_page_tree(&id)?;
        let plugin = registry.get(&id)?;
        let folder = plugin
            .manifest
            .page_folders()
            .filter_map(|folder| registry.page_folder(plugin, folder))
            .find(|folder| bool::from(folder.key().as_bytes().ct_eq(key.as_bytes())))?;
        folder.read(&path)
    })
    .await;
    let Ok(Some((content_type, bytes))) = found else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, content_type),
            (
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable",
            ),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            // For an SVG that is opened as a document.
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; sandbox",
            ),
        ],
        bytes,
    )
        .into_response()
}
