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
  private var loaded: CheckedContinuation<Void, Never>?

  /// Says whether no sign-in, draft or database is left.
  static func clear(_ origin: URL) async -> Bool {
    let page = ServerData()
    await page.open(origin)
    _ = await page.clearOnce(origin)
    // The server's page has just closed, and can still store a last draft.
    try? await Task.sleep(nanoseconds: 1_000_000_000)
    return await page.clearOnce(origin)
  }

  /// An empty page at the server's address, without asking the server.
  private func open(_ origin: URL) async {
    web.navigationDelegate = self
    await withCheckedContinuation { done in
      loaded = done
      web.loadHTMLString("", baseURL: origin)
    }
  }

  private func clearOnce(_ origin: URL) async -> Bool {
    let left = try? await web.callAsyncJavaScript(Self.script, contentWorld: .page) as? Int
    let cookies = WKWebsiteDataStore.default().httpCookieStore
    for cookie in await cookies.allCookies() where isOf(origin, cookie) { await cookies.deleteCookie(cookie) }
    let signedIn = await cookies.allCookies().contains { isOf(origin, $0) }
    return left == 0 && !signedIn
  }

  /// One for a whole domain stays, as other servers may share it: that of a sign-in in front of several, for example.
  private func isOf(_ origin: URL, _ cookie: HTTPCookie) -> Bool {
    let domain = cookie.domain.lowercased()
    return (domain.hasPrefix(".") ? String(domain.dropFirst()) : domain) == origin.host?.lowercased()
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
