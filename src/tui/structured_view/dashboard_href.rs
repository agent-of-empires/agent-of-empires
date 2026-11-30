/// Resolve a link against the browser-reachable dashboard, not the Daemon's
/// API transport. Absolute HTTP(S) links pass through. Keep bootstrap query
/// parameters such as `token` when resolving a relative link.
pub(super) fn resolve_href(dashboard_url: Option<&str>, href: &str) -> std::io::Result<String> {
    if crate::util::is_http_url(href) {
        return Ok(href.to_string());
    }
    let dashboard_url = dashboard_url.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "this relative link needs a reachable dashboard; start `aoe serve` or set AOE_DASHBOARD_URL",
        )
    })?;
    let mut base = reqwest::Url::parse(dashboard_url).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid dashboard origin: {error}"),
        )
    })?;
    let (href_path, href_fragment) = match href.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment)),
        None => (href, None),
    };
    let (href_path, href_query) = match href_path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (href_path, None),
    };
    let query = match (base.query(), href_query) {
        (Some(base), Some(href)) => Some(format!("{base}&{href}")),
        (Some(base), None) => Some(base.to_owned()),
        (None, Some(href)) => Some(href.to_owned()),
        (None, None) => None,
    };
    base.set_path(href_path);
    base.set_query(query.as_deref());
    base.set_fragment(href_fragment);
    Ok(base.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_href_joins_only_relative_paths() {
        let base = "http://127.0.0.1:8080";
        assert_eq!(
            resolve_href(Some(base), "https://example.com/pr/1").unwrap(),
            "https://example.com/pr/1"
        );
        assert_eq!(
            resolve_href(Some(base), "/session/xyz").unwrap(),
            "http://127.0.0.1:8080/session/xyz"
        );
    }

    #[test]
    fn resolve_href_retains_dashboard_bootstrap_token() {
        assert_eq!(
            resolve_href(
                Some("http://127.0.0.1:8080/?token=secret"),
                "/session/xyz?tab=activity"
            )
            .unwrap(),
            "http://127.0.0.1:8080/session/xyz?token=secret&tab=activity"
        );
    }

    #[test]
    fn relative_href_fails_closed_without_a_dashboard() {
        let error = resolve_href(None, "/session/xyz").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}
