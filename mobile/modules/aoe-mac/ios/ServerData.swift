import WebKit

/// What the web view keeps for one server: its sign-in, drafts and caches. WebKit's own way to delete goes by the main
/// domain, which all servers of one Tailscale network share.
@MainActor
final class ServerData: NSObject, WKNavigationDelegate {
  private static let script = """
    localStorage.clear();
    for (const { name } of await indexedDB.databases()) {
      await new Promise((done) => {
        const request = indexedDB.deleteDatabase(name);
        request.onsuccess = request.onerror = done;
        // It waits for a page that still has it open.
        setTimeout(done, 2000);
      });
    }
    if (self.caches) for (const name of await caches.keys()) await caches.delete(name);
    return localStorage.length + (await indexedDB.databases()).length;
    """

  private let web = WKWebView(frame: .zero)
  private let origin: URL
  private let others: [URL]
  private var loaded: CheckedContinuation<Void, Never>?

  private init(_ origin: URL, others: [URL]) {
    self.origin = origin
    self.others = others
  }

  /// Says whether no sign-in, draft or database is left. `others` are the servers that stay in the list.
  static func clear(_ origin: URL, others: [URL]) async -> Bool {
    let page = ServerData(origin, others: others)
    await page.open()
    _ = await page.clearOnce()
    // The server's page has just closed, and can still store a last draft.
    try? await Task.sleep(nanoseconds: 1_000_000_000)
    await clearCache()
    return await page.clearOnce()
  }

  /// Pictures and answers, which aoe lets a page keep for up to a year. For all servers, as WebKit can't tell those of one
  /// main domain apart: the others load again what they need.
  private static func clearCache() async {
    let kinds: Set<String> = [WKWebsiteDataTypeDiskCache, WKWebsiteDataTypeMemoryCache]
    await WKWebsiteDataStore.default().removeData(ofTypes: kinds, modifiedSince: .distantPast)
    // Of the app's own requests (src/lookAt.ts).
    URLCache.shared.removeAllCachedResponses()
  }

  /// An empty page at the server's address, without asking the server.
  private func open() async {
    web.navigationDelegate = self
    await withCheckedContinuation { done in
      loaded = done
      web.loadHTMLString("", baseURL: origin)
    }
  }

  private func clearOnce() async -> Bool {
    let left = try? await web.callAsyncJavaScript(Self.script, contentWorld: .page) as? Int
    let cookies = WKWebsiteDataStore.default().httpCookieStore
    for cookie in await cookies.allCookies() where goes(cookie) { await cookies.deleteCookie(cookie) }
    let signedIn = await cookies.allCookies().contains { goes($0) }
    return left == 0 && !signedIn
  }

  /// aoe's own are for its host alone. One with a dot in front, as from a sign-in in front of several servers, also
  /// counts for the hosts below, and stays while another server uses it.
  private func goes(_ cookie: HTTPCookie) -> Bool {
    guard let host = origin.host?.lowercased() else { return false }
    let domain = cookie.domain.lowercased()
    if domain == host { return true }
    return domain == ".\(host)" && !others.contains { ".\($0.host?.lowercased() ?? "")".hasSuffix(domain) }
  }

  func webView(_ web: WKWebView, didFinish navigation: WKNavigation!) { finish() }
  func webView(_ web: WKWebView, didFail navigation: WKNavigation!, withError error: Error) { finish() }
  func webView(_ web: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) { finish() }
  func webViewWebContentProcessDidTerminate(_ web: WKWebView) { finish() }

  private func finish() {
    loaded?.resume()
    loaded = nil
  }
}
