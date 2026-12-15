//! Serving the embedded web bundle and the files under the public dir.

use rust_embed::Embed;

#[derive(Embed)]
#[folder = "web/dist/"]
pub(super) struct StaticAssets;

/// The page bridge, with `</` escaped so it can sit inside a plugin page's script tag.
pub(crate) fn plugin_page_bridge_source() -> Option<String> {
    let file = StaticAssets::get("plugin-page-bridge.js")?;
    std::str::from_utf8(file.data.as_ref())
        .ok()
        .map(|text| text.replace("</", "<\\/"))
}

pub(super) async fn serve_index(
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> impl axum::response::IntoResponse {
    let path = uri.path().trim_start_matches('/');
    if !path.is_empty()
        && path != "index.html"
        && path.contains('.')
        && StaticAssets::get(path).is_some()
    {
        return serve_embedded_file(path, &headers);
    }
    serve_embedded_file("index.html", &headers)
}

pub(super) async fn serve_asset(
    axum::extract::Path(path): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> impl axum::response::IntoResponse {
    serve_embedded_file(&format!("assets/{}", path), &headers)
}

pub(super) async fn serve_public_file(
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> impl axum::response::IntoResponse {
    // Strip leading slash to match rust-embed paths
    let path = uri.path().trim_start_matches('/');
    serve_embedded_file(path, &headers)
}

/// The content-hashed entry bundle filename (`index-<hash>.js`) baked into the embedded
/// `index.html`. This is the dashboard's build identity.
pub fn web_build_id() -> Option<&'static str> {
    static ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let index = StaticAssets::get("index.html")?;
        let html = std::str::from_utf8(index.data.as_ref()).ok()?;
        extract_web_build_id(html)
    })
    .as_deref()
}

/// Pull `index-<hash>.js` out of the built index.html. Vite names the
/// entry chunk `assets/index-<hash>.js`; lazy chunks get their own
/// names, so the first match is the entry.
pub(super) fn extract_web_build_id(html: &str) -> Option<String> {
    let start = html.find("assets/index-")?;
    let name = &html[start + "assets/".len()..];
    let end = name.find(".js")?;
    Some(format!("{}.js", &name[..end]))
}

pub(super) fn serve_embedded_file(
    path: &str,
    request_headers: &axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    match StaticAssets::get(path) {
        Some(file) => respond(
            path,
            file.data,
            &file.metadata.sha256_hash(),
            request_headers,
        ),
        None => (axum::http::StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

/// Weak ETag from the content hash, so `no-cache` revalidation costs a 304
/// instead of a re-download. Weak because the compression layer serves the
/// same asset as identity or gzip bytes under one tag, and `Vary` keeps caches
/// from mixing them.
fn respond(
    path: &str,
    data: std::borrow::Cow<'_, [u8]>,
    hash: &[u8],
    request_headers: &axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    use std::fmt::Write;

    let mut etag = String::with_capacity(hash.len() * 2 + 4);
    etag.push_str("W/\"");
    for b in hash {
        let _ = write!(etag, "{:02x}", b);
    }
    etag.push('"');
    let cache_control = cache_control_for(path).to_string();
    let weak = |t: &str| t.trim().trim_start_matches("W/").to_string();
    if request_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| inm.split(',').any(|t| weak(t) == weak(&etag)))
    {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, cache_control),
                (header::VARY, "Accept-Encoding".to_string()),
            ],
        )
            .into_response();
    }
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime.as_ref().to_string()),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, cache_control),
            (header::VARY, "Accept-Encoding".to_string()),
        ],
        data.into_owned(),
    )
        .into_response()
}

/// Cache policy for embedded dashboard files.
pub(super) fn cache_control_for(path: &str) -> &'static str {
    if is_content_hashed_asset(path) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

/// True for `assets/<name>-<hash>.<ext>` where `<hash>` is a Rollup content hash.
pub(super) fn is_content_hashed_asset(path: &str) -> bool {
    let Some(name) = path.strip_prefix("assets/") else {
        return false;
    };
    let Some((stem, _ext)) = name.rsplit_once('.') else {
        return false;
    };
    let bytes = stem.as_bytes();
    if bytes.len() < 9 || bytes[bytes.len() - 9] != b'-' {
        return false;
    }
    bytes[bytes.len() - 8..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{header, HeaderMap, HeaderValue, StatusCode};

    #[test]
    fn revalidation_matches_weakly_and_both_statuses_vary_on_encoding() {
        let hash = [0xab_u8; 4];
        let tag = "W/\"abababab\"";
        let get = |inm: Option<&str>| {
            let mut headers = HeaderMap::new();
            if let Some(v) = inm {
                headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(v).unwrap());
            }
            respond("index.html", b"<html>".as_slice().into(), &hash, &headers)
        };
        for (inm, status) in [
            (None, StatusCode::OK),
            (Some(tag), StatusCode::NOT_MODIFIED),
            (Some("\"abababab\""), StatusCode::NOT_MODIFIED),
            (Some("\"other\", W/\"abababab\""), StatusCode::NOT_MODIFIED),
            (Some("\"other\""), StatusCode::OK),
        ] {
            let res = get(inm);
            assert_eq!(res.status(), status, "{inm:?}");
            assert_eq!(res.headers()[header::ETAG], tag, "{inm:?}");
            assert_eq!(res.headers()[header::VARY], "Accept-Encoding", "{inm:?}");
        }
    }

    #[test]
    fn cache_control_immutable_only_for_hashed_assets() {
        assert_eq!(
            cache_control_for("assets/index-DKenwdW0.js"),
            "public, max-age=31536000, immutable"
        );
        // Rollup hashes draw from the base64url alphabet (`_` and `-`
        // included), and chunk base names can themselves contain `-`.
        assert_eq!(
            cache_control_for("assets/StructuredView-DM_xphSL.js"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            cache_control_for("assets/theme-bootstrap-Ab12Cd34.css"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(cache_control_for("index.html"), "no-cache");
        assert_eq!(cache_control_for("sw.js"), "no-cache");
        assert_eq!(cache_control_for("plugin-page-bridge.js"), "no-cache");
        assert_eq!(
            cache_control_for("fonts/GeistMono-Regular.woff2"),
            "no-cache"
        );
        // Un-hashed files under assets/ must NOT be pinned for a year.
        assert_eq!(cache_control_for("assets/logo.svg"), "no-cache");
        assert_eq!(cache_control_for("assets/readme"), "no-cache");
        assert_eq!(cache_control_for("assets/short-a1.js"), "no-cache");

        let html = r#"<head><script type="module" crossorigin src="/assets/index-DKenwdW0.js"></script>
<link rel="modulepreload" crossorigin href="/assets/vendor-Bx91yz.js"></head>"#;
        assert_eq!(
            extract_web_build_id(html).as_deref(),
            Some("index-DKenwdW0.js")
        );
        assert_eq!(extract_web_build_id("<html><body>hi</body></html>"), None);
    }

    #[test]
    fn plugin_page_bridge_script_is_embedded() {
        let file = StaticAssets::get("plugin-page-bridge.js").expect("plugin-page-bridge.js");
        let text = std::str::from_utf8(file.data.as_ref()).unwrap();
        assert!(text.contains("aoePageBridge"));
    }
}
